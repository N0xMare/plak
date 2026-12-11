//! Immutable reviewed production-model admission for the `OpenAI` Platform route.

use std::collections::BTreeMap;

use plakous_model::{
    Capability, CapabilityConstraints, CapabilitySet, FactProvenance, FactSource, FeatureSupport,
    ModelAdapterProfileId, ModelFamilyId, ModelId, ResolvedModelDescriptor, Support, Timestamp,
};
use plakous_model::{HostedTool, ModelRequest, ReasoningEffort, ReasoningPolicy, ToolChoice};

use crate::openai::{ConfigError, OpenAiRoute, ResponsesFeature, StorageMode};

/// The only harness profile admitted by this manifest revision.
pub(in crate::openai) const OPENAI_GPT_56_PLATFORM_PROFILE_ID: &str =
    "openai.platform.gpt-5.6.2026-07-31.r2";
/// Reviewed GPT-6 Sol/Luna Responses profile.
pub(in crate::openai) const OPENAI_GPT_6_PLATFORM_PROFILE_ID: &str =
    "openai.platform.gpt-6.2026-09-22.r1";
/// Reviewed GPT-6.2 Sol/Astra Responses profile.
pub(in crate::openai) const OPENAI_GPT_62_PLATFORM_PROFILE_ID: &str =
    "openai.platform.gpt-6.2.2026-11-17.r1";
/// Reviewed GPT-6.3 Astra Responses profile.
pub(in crate::openai) const OPENAI_GPT_63_PLATFORM_PROFILE_ID: &str =
    "openai.platform.gpt-6.3.2026-12-11.r1";
/// UTC second at which the official model documentation was reviewed.
pub(in crate::openai) const OPENAI_PLATFORM_MODEL_MANIFEST_REVIEWED_AT_UNIX_SECONDS: u64 =
    1_794_873_600;
/// When this review is due for renewal, 90 days after it. It drives only
/// doctor and status notes and the publish floor; the route never refuses on
/// the calendar.
pub const OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS: u64 =
    OPENAI_PLATFORM_MODEL_MANIFEST_REVIEWED_AT_UNIX_SECONDS + 90 * 86_400;

const GPT_56_FAMILY_ID: &str = "gpt-5.6";
const GPT_6_FAMILY_ID: &str = "gpt-6";
const GPT_62_FAMILY_ID: &str = "gpt-6.2";
const GPT_63_FAMILY_ID: &str = "gpt-6.3";
/// UTC second of the GPT-6.3 Astra model-page review (2026-12-11).
const GPT_63_FACTS_REVIEWED_AT_UNIX_SECONDS: u64 = 1_796_947_200;
/// Reviewed maximum output tokens for every Platform row.
pub(in crate::openai) const OPENAI_PLATFORM_MAX_OUTPUT_TOKENS: u32 = 128_000;

// Sources reviewed 2026-11-17:
// - https://developers.openai.com/api/docs/models
// - https://developers.openai.com/api/docs/guides/latest-model
// - the exact /api/docs/models/gpt-5.6-{sol,terra,luna} and
//   /api/docs/models/gpt-6-{sol,luna} pages
// - https://developers.openai.com/api/docs/models/gpt-6.2-sol
// - https://developers.openai.com/api/docs/models/gpt-6.2-astra
// - https://developers.openai.com/api/docs/models/gpt-6.3-astra (2026-12-11)
// - https://developers.openai.com/api/docs/guides/reasoning
// - https://developers.openai.com/api/docs/guides/conversation-state
// - https://platform.openai.com/docs/models/default-usage-policies-by-endpoint
//
// Portable ReasoningEffort includes Ultra for subscription/Codex routes. The
// Platform rows admit only the current documented named GPT-5.6 efforts.
const REVIEWED_ROWS: [ReviewedPlatformRow; 8] = [
    ReviewedPlatformRow::new(
        "gpt-6.3-astra",
        GPT_63_FAMILY_ID,
        OPENAI_GPT_63_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-6.2-sol",
        GPT_62_FAMILY_ID,
        OPENAI_GPT_62_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-6.2-astra",
        GPT_62_FAMILY_ID,
        OPENAI_GPT_62_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-5.6-sol",
        GPT_56_FAMILY_ID,
        OPENAI_GPT_56_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-5.6-terra",
        GPT_56_FAMILY_ID,
        OPENAI_GPT_56_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-5.6-luna",
        GPT_56_FAMILY_ID,
        OPENAI_GPT_56_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-6-sol",
        GPT_6_FAMILY_ID,
        OPENAI_GPT_6_PLATFORM_PROFILE_ID,
    ),
    ReviewedPlatformRow::new(
        "gpt-6-luna",
        GPT_6_FAMILY_ID,
        OPENAI_GPT_6_PLATFORM_PROFILE_ID,
    ),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReviewedPlatformRow {
    requested_model: &'static str,
    response_model: &'static str,
    family: &'static str,
    profile: &'static str,
    max_output_tokens: u32,
}

impl ReviewedPlatformRow {
    const fn new(model: &'static str, family: &'static str, profile: &'static str) -> Self {
        Self {
            requested_model: model,
            response_model: model,
            family,
            profile,
            max_output_tokens: OPENAI_PLATFORM_MAX_OUTPUT_TOKENS,
        }
    }

    fn facts_reviewed_at(self) -> u64 {
        // A new row's review does not change the provenance of unchanged rows.
        match self.family {
            GPT_63_FAMILY_ID => GPT_63_FACTS_REVIEWED_AT_UNIX_SECONDS,
            GPT_62_FAMILY_ID => OPENAI_PLATFORM_MODEL_MANIFEST_REVIEWED_AT_UNIX_SECONDS,
            _ => 1_794_700_800,
        }
    }
}

/// Crate-issued proof that one exact descriptor came from `REVIEWED_ROWS`.
///
/// The type is crate-visible only so the target constructor can retain it; its
/// field and the private marker cannot be constructed outside this module.
#[derive(Clone, Debug)]
pub(in crate::openai) struct ReviewedPlatformManifestWitness {
    row_index: usize,
    context: Option<std::sync::Arc<plakous_model::ContextContract>>,
    _private: PrivateManifestWitness,
}

#[derive(Clone, Debug)]
struct PrivateManifestWitness;

pub(in crate::openai) struct ReviewedPlatformAdmission {
    pub(in crate::openai) descriptor: ResolvedModelDescriptor,
    pub(in crate::openai) witness: ReviewedPlatformManifestWitness,
}

pub(in crate::openai) fn admit_reviewed_platform_model(
    route: &OpenAiRoute,
    requested_model: &ModelId,
    response_model: &ModelId,
    family: Option<&ModelFamilyId>,
    profile: &ModelAdapterProfileId,
) -> Result<ReviewedPlatformAdmission, ConfigError> {
    let row_index = REVIEWED_ROWS
        .iter()
        .position(|row| {
            requested_model.as_str() == row.requested_model
                && response_model.as_str() == row.response_model
                && family.map(ModelFamilyId::as_str) == Some(row.family)
                && profile.as_str() == row.profile
        })
        .ok_or(ConfigError::UnknownPlatformManifestTuple)?;
    let descriptor = descriptor_for_row(route, REVIEWED_ROWS[row_index])?;
    Ok(ReviewedPlatformAdmission {
        descriptor,
        witness: ReviewedPlatformManifestWitness {
            row_index,
            context: None,
            _private: PrivateManifestWitness,
        },
    })
}

pub(in crate::openai) fn validate_reviewed_platform_witness(
    route: &OpenAiRoute,
    descriptor: &ResolvedModelDescriptor,
    witness: &ReviewedPlatformManifestWitness,
) -> Result<(), ConfigError> {
    let row = REVIEWED_ROWS
        .get(witness.row_index)
        .copied()
        .ok_or(ConfigError::PlatformManifestBinding)?;
    let mut expected = descriptor_for_row(route, row)?;
    if let Some(context) = &witness.context {
        expected = expected.with_context_contract(context.as_ref().clone());
    }
    if &expected != descriptor {
        return Err(ConfigError::PlatformManifestBinding);
    }
    Ok(())
}

pub(in crate::openai) fn validate_reviewed_platform_request(
    descriptor: &ResolvedModelDescriptor,
    witness: &ReviewedPlatformManifestWitness,
    request: &ModelRequest,
) -> Result<(), ConfigError> {
    let row = REVIEWED_ROWS
        .get(witness.row_index)
        .copied()
        .ok_or(ConfigError::PlatformManifestBinding)?;
    if descriptor.requested_model().as_str() != row.requested_model
        || descriptor.reported_model().map(ModelId::as_str) != Some(row.response_model)
        || descriptor.model_family().map(ModelFamilyId::as_str) != Some(row.family)
        || descriptor.profile().as_str() != row.profile
    {
        return Err(ConfigError::PlatformManifestBinding);
    }
    if request
        .limits()
        .max_output_tokens()
        .is_some_and(|limit| limit.get() > row.max_output_tokens)
    {
        return Err(ConfigError::MaximumOutputTokensExceeded);
    }
    if !request.hosted_tools().is_empty()
        && (row.requested_model != "gpt-5.6-sol"
            || request.hosted_tools() != [HostedTool::ProgrammaticComposition])
    {
        return Err(ConfigError::UnsupportedToolForm);
    }
    if row.family == GPT_62_FAMILY_ID
        && matches!(
            request.reasoning(),
            ReasoningPolicy::Disabled
                | ReasoningPolicy::Enabled {
                    effort: Some(ReasoningEffort::None),
                    ..
                }
        )
    {
        return Err(ConfigError::UnsupportedReasoningEffort);
    }
    validate_platform_adapter_request(request)
}

fn validate_platform_adapter_request(request: &ModelRequest) -> Result<(), ConfigError> {
    validate_adapter_request(request)?;
    if matches!(
        request.reasoning(),
        ReasoningPolicy::Enabled {
            effort: Some(ReasoningEffort::Ultra | ReasoningEffort::TokenBudget(_)),
            ..
        }
    ) {
        return Err(ConfigError::UnsupportedReasoningEffort);
    }
    Ok(())
}

#[cfg(feature = "openai-native-auth")]
pub(in crate::openai) fn validate_unscoped_adapter_request(
    request: &ModelRequest,
) -> Result<(), ConfigError> {
    // A finite requested cap is a caller safety ceiling, not a claim about the
    // native catalog model's maximum. The request grammar already bounds it to
    // u32; a lower unsupported value can be rejected by the provider without
    // making the route unsafe or falsely promoting a capability fact.
    // Parallel concurrency is allowed here; encode still requires ParallelTools
    // capability evidence + route conformance.
    validate_adapter_request(request)
}

fn validate_adapter_request(request: &ModelRequest) -> Result<(), ConfigError> {
    if request.tools().iter().any(|tool| {
        crate::families::responses::is_unprojected_string_custom_tool_definition(
            request,
            tool.definition(),
        )
    }) {
        return Err(ConfigError::UnsupportedToolForm);
    }
    match request.tool_choice() {
        ToolChoice::Auto | ToolChoice::None if request.tools().is_empty() => {}
        ToolChoice::Auto | ToolChoice::None | ToolChoice::Required
            if !request.tools().is_empty() => {}
        ToolChoice::Specific(name)
            if request
                .tools()
                .iter()
                .filter(|tool| tool.definition().name() == name)
                .count()
                == 1 => {}
        _ => return Err(ConfigError::InvalidToolChoice),
    }
    // Responses-family efforts for Codex subscription + the Platform API.
    // Low|Medium|High always; XHigh|Max|Ultra admitted for 5.6-class wire
    // (request.rs already maps them). Explicit `none` is the API ladder's
    // no-reasoning level. Codex catalog compile has no `none` bit, so a
    // subscription request does not reach here with it. TokenBudget is not
    // a Responses form.
    match request.reasoning() {
        ReasoningPolicy::Disabled
        | ReasoningPolicy::Enabled {
            effort:
                None
                | Some(
                    ReasoningEffort::None
                    | ReasoningEffort::Low
                    | ReasoningEffort::Medium
                    | ReasoningEffort::High
                    | ReasoningEffort::XHigh
                    | ReasoningEffort::Max
                    | ReasoningEffort::Ultra,
                ),
            ..
        } => {}
        ReasoningPolicy::Enabled {
            effort: Some(ReasoningEffort::TokenBudget(_)),
            ..
        } => return Err(ConfigError::UnsupportedReasoningBudget),
        _ => return Err(ConfigError::UnsupportedReasoningEffort),
    }
    Ok(())
}

fn descriptor_for_row(
    route: &OpenAiRoute,
    row: ReviewedPlatformRow,
) -> Result<ResolvedModelDescriptor, ConfigError> {
    let observed_at = fixed_timestamp(row.facts_reviewed_at())?;
    let provenance = FactProvenance::new(FactSource::BuiltIn, observed_at, None);
    let mut features = BTreeMap::from([
        (
            Capability::Streaming,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    None,
                    Some("Responses API streaming; exact manifest row".to_owned()),
                ),
                provenance,
            ),
        ),
        (
            Capability::Tools,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    None,
                    Some("client function tools; non-parallel adapter subset".to_owned()),
                ),
                provenance,
            ),
        ),
        (
            Capability::ImageInput,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    None,
                    Some(
                        "input_image data URLs; GPT-5 and later accept text and image input"
                            .to_owned(),
                    ),
                ),
                provenance,
            ),
        ),
        (
            Capability::Reasoning,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    None,
                    Some("documented efforts low, medium, high, xhigh, max".to_owned()),
                ),
                provenance,
            ),
        ),
    ]);
    if route.storage() == StorageMode::ProviderStored
        && route
            .conformance()
            .supports(ResponsesFeature::PreviousResponseId)
    {
        features.insert(
            Capability::Continuation,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    None,
                    Some(
                        "official Platform /v1/responses route with store=true; exact response-ID prefix reuse"
                            .to_owned(),
                    ),
                ),
                FactProvenance::new(FactSource::RouteEvidence, observed_at, None),
            ),
        );
    }
    if row.requested_model == "gpt-5.6-sol"
        && route.access_mode() == crate::openai::AccessMode::LocalFixture
    {
        features.insert(
            Capability::HostedProgrammaticToolCalling,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    None,
                    Some("OpenAI Platform programmatic tool calling; exact gpt-5.6-sol offline profile".to_owned()),
                ),
                FactProvenance::new(FactSource::RouteEvidence, observed_at, None),
            ),
        );
    }
    Ok(ResolvedModelDescriptor::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        route.dialect().protocol().clone(),
        route.id().clone(),
        ModelId::new(row.requested_model).map_err(|_| ConfigError::PlatformManifestBinding)?,
        Some(ModelId::new(row.response_model).map_err(|_| ConfigError::PlatformManifestBinding)?),
        Some(ModelFamilyId::new(row.family).map_err(|_| ConfigError::PlatformManifestBinding)?),
        ModelAdapterProfileId::new(row.profile)
            .map_err(|_| ConfigError::PlatformManifestBinding)?,
        CapabilitySet::new(features, BTreeMap::new()),
    ))
}

fn fixed_timestamp(seconds: u64) -> Result<Timestamp, ConfigError> {
    Timestamp::new(seconds, 0).map_err(|_| ConfigError::PlatformManifestBinding)
}

/// Attaches an explicit caller operating envelope without claiming provider capacity.
pub(in crate::openai) fn with_context_envelope(
    mut admission: ReviewedPlatformAdmission,
    route: &OpenAiRoute,
    maximum: std::num::NonZeroU64,
) -> Result<ReviewedPlatformAdmission, ConfigError> {
    use plakous_model::{
        CapacityCertificate, CapacityRule, ContextContract, ContextEvidenceSource,
        CountCertificateKind, Digest, DigestDomain, EvidenceFreshness, MeasurementCertificate,
        ProtocolId, RuntimeModelAuthority,
    };
    let build = || -> Result<ContextContract, Box<dyn std::error::Error>> {
        let binding = RuntimeModelAuthority::authority_class_for(
            route.account_binding()?,
            route.credential_authority_binding()?,
        )?;
        let declaration = Digest::sha256(
            DigestDomain::ProviderSemanticEvidence,
            1,
            &[
                b"openai-platform-caller-wire-envelope-v1",
                &maximum.get().to_be_bytes(),
            ],
        )?;
        let freshness = EvidenceFreshness::new(
            fixed_timestamp(REVIEWED_ROWS[admission.witness.row_index].facts_reviewed_at())?,
            None,
        )?;
        let capacity = CapacityCertificate::custom_envelope(
            "openai-platform-caller-input-envelope",
            "v1",
            CapacityRule::ProviderReservedInput {
                reported_context_window: None,
                maximum_projected_input: maximum.get(),
                auto_compact_input: None,
            },
            binding,
            freshness,
            declaration,
            "v1",
        )?;
        let measurement = MeasurementCertificate::new(
            "openai-platform-complete-wire-bytes",
            "v1",
            "complete-lowered-wire-byte-upper-bound",
            "v1",
            ContextEvidenceSource::CallerDeclaration,
            CountCertificateKind::CustomEnvelopeUpperBound { declaration },
            Some(binding),
            freshness,
        )?;
        Ok(ContextContract::new(
            ProtocolId::new("responses-family")?,
            "responses-wire-bytes-openai-platform-v1",
            "responses-canonical-openai-platform-v1",
            "openai-platform-output-reservation-v1",
            capacity,
            vec![measurement],
        )?)
    };
    let context = build().map_err(|_| ConfigError::LocalFixtureContext)?;
    admission.descriptor = admission.descriptor.with_context_contract(context.clone());
    admission.witness.context = Some(std::sync::Arc::new(context));
    Ok(admission)
}
