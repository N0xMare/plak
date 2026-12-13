//! A Codex resolution past its catalog window: its side requests refuse
//! before the socket, and a fresh read of the unchanged row compiles to the
//! same configuration identities, so a host's re-resolution swaps the model
//! and its side-request ports together (spec 01 §7.4).

use std::sync::Mutex;

use crate::families::responses::{ResponsesRetrievalErrorKind, ResponsesRetrievalQuery};
use plakous_model::{
    ContextAdmissionRequirement, CredentialSelectionId, LocalDurabilityDisposition,
    ModelAdapterProfileId, OutputBoundDisposition, OutputPolicy, ParallelToolDisposition,
    ProcessingTierDisposition, ProviderAuthorityClassId, ProviderBehaviorConfiguration,
    ProviderProfileRevisionId, ProviderRouteSelection, ProviderStorageDisposition,
    ReasoningEffortDisposition, ReasoningIncludeDisposition, ReasoningSummaryDisposition,
    ReplayDisposition, ResponseStateDisposition, RetentionDisposition, RouteId,
    SelectedProviderConfiguration, ToolChoice, ToolPresentationMode,
};

use super::*;

const MODEL: &str = "gpt-5.6-luna";
/// Past the six-hour catalog window of a read at the review time.
const PAST_WINDOW: u64 = 7 * 60 * 60;

struct SettableClock(Mutex<Timestamp>);

impl Clock for SettableClock {
    fn now(&self) -> Timestamp {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SettableClock {
    fn set(&self, at: Timestamp) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = at;
    }
}

fn search() -> ResponsesRetrievalQuery {
    ResponsesRetrievalQuery::WebSearch {
        query: "rust 1.99".to_owned(),
        allowed_domains: Vec::new(),
        blocked_domains: Vec::new(),
    }
}

/// The selection a hosted Codex line configures, as its `codex` route does.
fn selected() -> TestResult<SelectedProviderConfiguration> {
    let profile = ModelAdapterProfileId::new(OPENAI_CODEX_COMPATIBILITY_PROFILE_ID)?;
    Ok(SelectedProviderConfiguration::new(
        ProviderRouteSelection::new(
            ProtocolId::new(crate::openai::OPENAI_CODEX_RESPONSES_PROTOCOL_ID)?,
            RouteId::new(crate::openai::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID)?,
            profile.clone(),
            ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)?,
            profile.clone(),
            ProviderProfileRevisionId::new(OPENAI_CODEX_SOURCE_REVISION)?,
            ProviderAuthorityClassId::new("oauth-subscription")?,
            CredentialSelectionId::new("primary")?,
            ModelId::new(MODEL)?,
        ),
        ProviderBehaviorConfiguration {
            processing_tier: ProcessingTierDisposition::Standard,
            tool_mode: ToolPresentationMode::Direct,
            reasoning_effort: ReasoningEffortDisposition::Enabled(ReasoningEffort::Low),
            reasoning_summary: ReasoningSummaryDisposition::Auto,
            reasoning_include: ReasoningIncludeDisposition::EncryptedContent,
            replay: ReplayDisposition::StrictEncrypted,
            cache: CachePolicy::Disabled,
            tools: Vec::new(),
            hosted_tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tools: ParallelToolDisposition::Disabled,
            output: OutputPolicy::default(),
            output_bound: OutputBoundDisposition::NoRequestBound,
            storage: ProviderStorageDisposition::DisabledOnWire,
            retention: RetentionDisposition::RouteContract {
                profile,
                revision: ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)?,
            },
            response_state: ResponseStateDisposition::Stateless,
            context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
            local_durability: LocalDurabilityDisposition::Ephemeral,
        },
    )?)
}

/// `selected` compiled against `model`'s authority now, as a hosted route
/// compiles it.
async fn compile(
    selected: &SelectedProviderConfiguration,
    clock: &SettableClock,
    model: Arc<dyn LanguageModel>,
    evidence: CodexModelResolutionEvidence,
) -> TestResult<(
    plakous_model::CompiledProviderConfiguration,
    CodexModelResolutionEvidence,
)> {
    let authority = model.revalidate_runtime_authority(clock.now()).await?;
    let configuration =
        crate::openai::compile_codex_subscription_configuration(selected, &authority, &evidence)?;
    Ok((configuration, evidence))
}

#[tokio::test]
async fn past_its_window_a_resolution_refuses_side_requests_and_a_fresh_read_compiles_the_same()
-> TestResult {
    let endpoint = test_endpoint().await?;
    let client = endpoint.client.clone();
    let (_private, slot) = private_slot()?;
    seed_ready_credential(
        &slot,
        "account-window",
        "subject-window",
        // Still valid past the window, so the fresh read claims no refresh.
        now_unix_secs() + PAST_WINDOW + 3_600,
    )?;
    let manager = manager_for_endpoint_with_gate(&slot, &endpoint, subscription_gate(2, 4)?)?;
    let catalog = || -> TestResult<Vec<u8>> {
        Ok(response(
            "200 OK",
            "application/json",
            &catalog_body(&[MODEL])?,
            "",
        ))
    };
    let server = spawn_sequence_then_probe(
        endpoint,
        vec![
            catalog()?,
            catalog()?,
            response(
                "200 OK",
                "application/json",
                br#"{"output":"Rust 1.99 shipped.","encrypted_output":"gAAA","results":[]}"#,
                "",
            ),
        ],
    );
    let clock = Arc::new(SettableClock(Mutex::new(review_timestamp())));
    let resolver =
        CodexModelResolver::new_for_test(manager, client, StandardOpenAiHttpConfig::default())?
            .clock(clock.clone());
    let selected = selected()?;

    resolver.refresh_catalog().await?;
    let (model, evidence, first_retrieval, _) = resolver.resolve_with_retrieval(MODEL)?;
    let (first, first_evidence) = compile(&selected, &clock, model, evidence).await?;

    clock.set(Timestamp::new(
        review_timestamp().seconds() + PAST_WINDOW,
        0,
    )?);
    let refused = first_retrieval
        .retrieve(search(), &plakous_model::CancellationToken::new())
        .await
        .err()
        .ok_or("an expired resolution searched")?;
    assert_eq!(refused.kind(), ResponsesRetrievalErrorKind::Unauthorized);
    assert!(
        refused
            .message()
            .starts_with("side request authority is not current"),
        "{}",
        refused.message()
    );

    resolver.refresh_catalog().await?;
    let (model, evidence, fresh_retrieval, _) = resolver.resolve_with_retrieval(MODEL)?;
    let (fresh, fresh_evidence) = compile(&selected, &clock, model, evidence).await?;
    assert!(fresh_evidence.catalog_observed_at() > first_evidence.catalog_observed_at());
    assert_eq!(fresh.selected_identity(), first.selected_identity());
    assert_eq!(fresh.effective_identity(), first.effective_identity());
    assert_eq!(
        fresh_evidence.route_fingerprint(),
        first_evidence.route_fingerprint()
    );
    assert_eq!(
        fresh_evidence.credential_selection_epoch(),
        first_evidence.credential_selection_epoch()
    );

    let outcome = fresh_retrieval
        .retrieve(search(), &plakous_model::CancellationToken::new())
        .await?;
    assert_eq!(outcome.text, "Rust 1.99 shipped.");
    let (requests, unexpected) = server.await??;
    assert!(!unexpected, "the refused side request reached the socket");
    assert_eq!(requests.len(), 3);
    Ok(())
}
