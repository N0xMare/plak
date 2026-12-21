#[cfg(not(target_arch = "wasm32"))]
use super::{Arc, RouteTransport, platform_credential_for_generation};
use super::{
    CredentialReference, EndpointOrigin, ErrorPhase, ModelErrorKind, OPENAI_PLATFORM_ORIGIN,
    OpenAiError, OpenAiKeySource, OpenAiPlatformModelFacts, ReasoningEffort, RetryClass,
    platform_generation_grant,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::custody::CredentialFields;
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
use crate::auth::custody::ProbeRead;
use crate::registry::catalog;
use crate::registry::models::{ModelRow, ModelTable, bundled};

const NOT_CODING_MARKERS: &[&str] = &[
    "tts",
    "whisper",
    "dall-e",
    "dalle",
    "embedding",
    "moderation",
    "realtime",
    "sora",
    "audio",
    "transcri",
    "image",
];

/// One `/v1/models` id. The live payload publishes nothing else admission reads.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OpenAiListedModel {
    /// Exact model id.
    pub id: String,
}
/// The same id checks a fetched page uses. Cached rows go through this before
/// classification, so a rewritten cache cannot admit an unsafe or repeated id.
/// An id that is not a safe token is skipped. Duplicate ids and an oversized
/// list fail.
///
/// # Errors
/// Returns a protocol error for a duplicate id or a list over the row bound.
pub fn accept_openai_listed_models(
    models: &[OpenAiListedModel],
) -> Result<Vec<OpenAiListedModel>, OpenAiError> {
    catalog::accept_tokens(models, |row| &row.id).map_err(list_error)
}

fn list_error(reason: &str) -> OpenAiError {
    OpenAiError::new(
        ErrorPhase::Request,
        ModelErrorKind::InvalidRequest,
        RetryClass::Never,
        format!("OpenAI model list {reason}"),
    )
}

fn table_error() -> OpenAiError {
    OpenAiError::new(
        ErrorPhase::Request,
        ModelErrorKind::InvalidConfiguration,
        RetryClass::Never,
        "the bundled OpenAI model table is malformed",
    )
}

/// Non-secret 16-hex-digit fingerprint of the key the route would send.
///
/// # Errors
/// Returns an error when the credential cannot be resolved.
pub fn openai_api_key_fingerprint(
    reference: &CredentialReference,
    source: &OpenAiKeySource,
) -> Result<String, OpenAiError> {
    let origin = EndpointOrigin::parse(OPENAI_PLATFORM_ORIGIN)
        .map_err(|_| list_error("origin is invalid"))?;
    let grant = platform_generation_grant(source, reference, &origin)
        .map_err(|_| list_error("credential is unavailable"))?;
    Ok(grant.listing_fingerprint())
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn list_openai_api_models(
    reference: &CredentialReference,
    source: &OpenAiKeySource,
    observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
    transport: &RouteTransport,
) -> Result<Vec<OpenAiListedModel>, OpenAiError> {
    use crate::registry::catalog::{OPENAI_MODELS, list_models};
    let client = catalog::client(transport, observer).map_err(list_error)?;
    let unavailable = |_| list_error("credential is unavailable");
    source
        .prepare()
        .await
        .map_err(|_| list_error("credential is unavailable"))?;
    let origin = EndpointOrigin::parse(OPENAI_PLATFORM_ORIGIN).map_err(|_| table_error())?;
    let grant = platform_generation_grant(source, reference, &origin).map_err(unavailable)?;
    let mut fields = CredentialFields::new();
    fields.push(
        "authorization",
        platform_credential_for_generation(source, reference, &origin, &grant)
            .map_err(unavailable)?,
    );
    Ok(list_models(&OPENAI_MODELS, &client, fields)
        .await
        .map_err(|_| list_error("lookup failed"))?
        .into_iter()
        .map(|id| OpenAiListedModel { id })
        .collect())
}

#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub fn models_probe() -> ProbeRead {
    ProbeRead::new(
        OPENAI_PLATFORM_ORIGIN,
        "/v1/models",
        catalog::json_headers(),
    )
}

pub fn openai_api_bundled_listing() -> Result<Vec<OpenAiListedModel>, OpenAiError> {
    Ok(bundled()
        .map_err(|_| table_error())?
        .rows(ModelTable::OpenAiApi)
        .map(|row| OpenAiListedModel {
            id: row.id().to_owned(),
        })
        .collect())
}

pub fn openai_api_models(listed: &[OpenAiListedModel]) -> Result<Vec<OpenAiApiModel>, OpenAiError> {
    let tables = bundled().map_err(|_| table_error())?;
    Ok(accept_openai_listed_models(listed)?
        .into_iter()
        .map(|listed| {
            let id = listed.id;
            let row = tables.row(ModelTable::OpenAiApi, &id);
            let facts = OpenAiPlatformModelFacts::from_model_id(&id);
            let status = classify(&id, facts, row);
            let profile = facts
                .filter(|_| status == OpenAiApiModelStatus::Usable)
                .map(OpenAiPlatformModelFacts::profile_id);
            OpenAiApiModel {
                id,
                profile,
                status,
                efforts: row.map_or_default(|r| r.efforts().to_vec()),
                max_input_tokens: row.and_then(ModelRow::max_input_tokens).unwrap_or_default(),
                max_tokens: row.map_or(0, ModelRow::max_tokens),
                price_threshold_input_tokens: row.and_then(ModelRow::price_threshold_input_tokens),
            }
        })
        .collect())
}

fn classify(
    id: &str,
    facts: Option<OpenAiPlatformModelFacts>,
    row: Option<&ModelRow>,
) -> OpenAiApiModelStatus {
    use catalog::ApiModelStatus::{NeedsReview, NotCodingModel, Usable};
    if catalog::has_marker(id, NOT_CODING_MARKERS) {
        return NotCodingModel(
            "audio, image, embedding, realtime, moderation, speech or video model".into(),
        );
    }
    if let (Some(facts), Some(ModelRow::OpenAiApi(row))) = (facts, row) {
        return if row.responses
            && !row.efforts.is_empty()
            && row.max_tokens == facts.max_output_tokens()
            && row.max_input_tokens > 0
        {
            Usable
        } else {
            NeedsReview("its reviewed facts are outside the platform profile".into())
        };
    }
    let lower = id.to_ascii_lowercase();
    let text = ["gpt-", "o1", "o3", "o4", "chatgpt-"]
        .iter()
        .any(|prefix| lower.starts_with(prefix));
    let reason = match id {
        "gpt-6-cyber" => {
            "requires approved Daybreak Red access and an unimplemented access_programs.cyber contract"
        }
        "gpt-6.1-terra" => {
            "visual reasoning and computer-use model; no reviewed coding/tool-mode profile"
        }
        "gpt-6-rosalind" => {
            "specialized life-sciences model; requires approved Rosalind Research access and a reviewed profile"
        }
        _ if text && facts.is_none() => {
            "this Responses model has no reviewed OpenAI platform profile"
        }
        _ if row.is_none() => "not in this build's reviewed OpenAI model table",
        _ => "this model is not reviewed for the OpenAI API",
    };
    NeedsReview(reason.into())
}

/// Whether Plak drives one listed `OpenAI` API model.
pub type OpenAiApiModelStatus = catalog::ApiModelStatus;

/// One listed `OpenAI` API model with the facts it would run under.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenAiApiModel {
    id: String,
    profile: Option<&'static str>,
    status: OpenAiApiModelStatus,
    efforts: Vec<ReasoningEffort>,
    max_input_tokens: u64,
    max_tokens: u32,
    /// Working-window cap: the documented price threshold, else the Codex
    /// per-model `context_window` when that is below the full input.
    price_threshold_input_tokens: Option<u64>,
}

#[test]
fn profile_names_the_family_while_v2_hashes_the_model() -> Result<(), OpenAiError> {
    let rows = openai_api_models(&[OpenAiListedModel {
        id: "gpt-5.6-luna".into(),
    }])?;
    let model = &rows[0];
    assert_eq!(
        model.profile(),
        Some(OpenAiPlatformModelFacts::Gpt56Luna.profile_id())
    );
    assert_ne!(model.profile(), Some(model.id.as_str()));
    assert_eq!(
        model.facts_digest(),
        catalog::facts_digest(
            b"openai.api-model-facts.v2",
            &model.id,
            Some(&model.id),
            &model.efforts,
            model.max_tokens
        )
    );
    Ok(())
}

impl OpenAiApiModel {
    catalog::model_accessors!(OpenAiApiModelStatus);

    /// Reviewed platform profile id, when a rule admits one.
    #[must_use]
    pub const fn profile(&self) -> Option<&'static str> {
        self.profile
    }
    /// Full input window: documented maximum input, else the context window.
    #[must_use]
    pub const fn max_input_tokens(&self) -> u64 {
        self.max_input_tokens
    }

    /// Canonical facts that bind a session.
    #[must_use]
    pub fn facts_digest(&self) -> String {
        catalog::facts_digest(
            b"openai.api-model-facts.v2",
            &self.id,
            // v2 recorded the admitted model id in the profile position.
            Some(self.profile.map_or("", |_| self.id.as_str())),
            &self.efforts,
            self.max_tokens,
        )
    }
}
