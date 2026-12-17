//! Shared Responses wire protocol, lifecycle and projection.
//!
//! Commercial integrations select closed policy data and supply exact route,
//! credential and model authority. The family exchange owns admission, physical
//! request accounting, retries and stream delivery.

// Protocol docs name OpenAI/OpenRouter/SuperGrok; Result-heavy pure wire helpers;
// lifecycle policy bool tables.
#![allow(
    clippy::doc_markdown,
    clippy::struct_excessive_bools,
    reason = "product names in ownership docs; pure Result helpers; policy bool tables"
)]
#![cfg_attr(
    test,
    allow(
        clippy::needless_pass_by_value,
        reason = "scenario tests spell out whole wire exchanges and own their fixtures"
    )
)]

mod artifact;
mod dialect;
mod json_fields;
mod project;

pub use artifact::{
    MAX_RESPONSES_ARTIFACT_BYTES, MAX_RESPONSES_REPLAY_BYTES, MAX_RESPONSES_REPLAY_ITEMS,
    RESPONSES_ARTIFACT_CODEC_REVISION, RESPONSES_ARTIFACT_SCHEMA_REVISION, ResponsesArtifact,
    ResponsesArtifactBinding, ResponsesArtifactCodec, ResponsesArtifactError,
    ResponsesArtifactFamily, ResponsesArtifactProduction, ResponsesArtifactReplayKind,
    ResponsesArtifactReuse, ResponsesArtifactReuseKind, ResponsesAuthorizedReplay,
    ResponsesCacheFact, ResponsesContinuation, ResponsesReplayContract, ResponsesReplayItem,
    ResponsesReplayPurpose, ResponsesSemanticRevisions, ResponsesStorageMode,
};
pub use dialect::ResponsesDialectProfile;
pub(in crate::families::responses) use dialect::{
    BomPolicy, FinishPolicy, SequencePolicy, TerminalPolicy,
};
pub(in crate::families::responses) use json_fields::{
    ResponsesFieldError, optional_object, optional_provider_label, required_object,
    required_provider_label, required_string, required_u32, required_u64, validate_provider_label,
};
pub use json_fields::{optional_string, optional_u64};
pub use project::FamilyProjectionError;
pub use project::{CanonicalIdSources, ProjectorLimits};
pub use request::{
    FunctionToolChoiceWire, FunctionToolWire, ReasoningEffortWire, function_call_item,
    function_call_output_item, input_text_part, join_instruction_texts, message_item,
    output_text_part,
};
pub(in crate::families::responses) use stream::ResponsesLifecycleError;
pub use stream::{
    LifecycleDialectPolicy, ResponseModelBinding, ResponsesStreamLimitError, ResponsesStreamLimits,
};

mod attempt;
mod images;
#[cfg(any(
    feature = "openai",
    all(
        any(not(target_arch = "wasm32"), feature = "gateway-client"),
        any(feature = "openrouter", feature = "xai")
    )
))]
pub(crate) mod model;
mod model_host;
#[cfg(all(
    feature = "gateway-client",
    any(
        feature = "openai",
        all(
            not(target_arch = "wasm32"),
            any(feature = "xai", feature = "openrouter")
        )
    )
))]
pub(crate) use model_host::journal::recover_responses_round;
#[cfg(all(
    feature = "gateway-client",
    any(
        feature = "openai-native-auth",
        all(feature = "xai-native-auth", not(target_arch = "wasm32"))
    )
))]
pub(crate) use model_host::journal::responses_recovery;
mod request;
mod response;
mod retrieval;
mod state;
mod stream;
#[cfg(any(
    feature = "openai-native-auth",
    all(
        any(not(target_arch = "wasm32"), feature = "gateway-client"),
        feature = "xai-native-auth"
    )
))]
pub(crate) mod subscription;
mod wire_accounting;

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "closed test fixtures use literal values"
)]
mod test_support;

use crate::auth::api_key::CredentialGenerationFingerprint;
#[cfg(test)]
use crate::auth::api_key::CredentialProviderTag;
pub use attempt::{
    PreparedResponsesAttempt, ResponsesAttempt, ResponsesAttemptBinding,
    ResponsesAttemptBuildError, ResponsesAttemptDialectData, ResponsesAttemptError,
    ResponsesAttemptFuture, ResponsesAttemptResponse, ResponsesAttemptTarget,
    ResponsesAttemptTerminal, ResponsesAuthorizationAdapter, ResponsesCredentialAuthority,
    ResponsesDispatchRejection, ResponsesHeaderBinding, ResponsesHttpService,
    ResponsesHttpStatusClass, ResponsesObservation, ResponsesOperationBinding,
    ResponsesPhysicalDispatchBinding, ResponsesPhysicalRequestBinding, ResponsesPreflightFn,
    ResponsesPreflightFuture, ResponsesPreflightRequest, ResponsesPreparedPhysicalRequest,
    ResponsesRevalidateFn, ResponsesRevalidationRequest, prepare_responses_attempt,
};
pub use images::{
    RESPONSES_IMAGE_EXCHANGE_TIMEOUT, ResponsesImageAuthorization, ResponsesImageEndpoint,
    ResponsesImageFlavor, ResponsesImageRequest, ResponsesImageSource, ResponsesImageTransport,
    run_responses_image,
};
pub use model_host::{
    PreparedResponsesModelExecution, ResponsesModelBuildError, ResponsesModelErrorHook, api_key,
    start_prepared_responses_model_call,
};
use project::canonical::project_canonical_terminal;
pub use project::canonical::{
    ResponsesCanonicalDialectData, ResponsesCanonicalObservationProjector,
    ResponsesCanonicalPolicy, ResponsesCanonicalProjectError, ResponsesCanonicalTool,
    ResponsesCanonicalToolKind, ResponsesCanonicalToolOwner,
};
use project::replay::seal_responses_family_artifact;
pub use project::replay::{
    ResponsesArtifactCandidateInput, ResponsesProjectError, ResponsesProviderRequestBinding,
    ResponsesReplayProjection, ResponsesTerminalProjection,
};
pub use request::{
    CustomToolPolicy, FunctionStrictPolicy, InstructionPlacementPolicy, LoweredResponsesRequest,
    MaxOutputTokensPolicy, ParallelToolCallsFieldPolicy, PromptCachePolicy,
    RESPONSES_FAMILY_POLICY_COMPILER_REVISION, RESPONSES_FAMILY_POLICY_SCHEMA_REVISION,
    RESPONSES_REQUEST_POLICY_EXECUTION_REVISION, ReasoningEffortPolicy, ReasoningIncludePolicy,
    ReasoningSummaryPolicy, ResponsesArtifactReplayBridge, ResponsesOutputReplayCoordinate,
    ResponsesPrefixBinding, ResponsesProtectedToolError, ResponsesProviderConfigurationError,
    ResponsesReplayContext, ResponsesReplayError, ResponsesReplayKind, ResponsesReplayMode,
    ResponsesReplayPolicy, ResponsesRequestAuthority, ResponsesRequestConfig,
    ResponsesRequestContentError, ResponsesRequestError, ResponsesRequestOptionError,
    ResponsesRequestPolicy, ResponsesRouterPolicy, ResponsesStoragePolicy, StoreFieldPolicy,
    StructuredOutputPolicy, ToolChoiceFieldPolicy, canonical_local_tools,
    compile_provider_configuration, compile_provider_configuration_with_implementation,
    compile_provider_configuration_with_implementation_and_router_policy,
    is_native_compaction_request, is_string_custom_tool_definition,
    is_unprojected_string_custom_tool_definition, lower_responses_request,
    validate_supported_family_policy,
};
pub(in crate::families::responses) use response::output_item_status;
pub(crate) use response::parse_unique_json_value;
pub use response::{
    MAX_URL_CITATION_TITLE_BYTES, ResponsesAnnotation, ResponsesContentPart,
    ResponsesHostDecodeError, ResponsesIncompleteDetails, ResponsesOutputItem,
    ResponsesProviderError, ResponsesProviderErrorClass, ResponsesProviderErrorPolicy,
    ResponsesReasoningContentPart, ResponsesReasoningSummaryPart, ResponsesResponse,
    ResponsesResponseLimits, ResponsesResponseStatus, ResponsesUsage, ResponsesUsagePolicy,
    parse_provider_error_with_policy,
};
pub use retrieval::{
    RESPONSES_RETRIEVAL_MAX_OUTPUT_TOKENS, ResponsesCredentialRefresh,
    ResponsesRetrievalAuthorization, ResponsesRetrievalDispatch, ResponsesRetrievalError,
    ResponsesRetrievalErrorKind, ResponsesRetrievalFlavor, ResponsesRetrievalGuard,
    ResponsesRetrievalLimits, ResponsesRetrievalOutcome, ResponsesRetrievalQuery,
    ResponsesRetrievalRequest, ResponsesRetrievalSource, ResponsesRetrievalTransport,
    ResponsesRetrievalUsage, lowest_responses_effort, run_responses_json_side_request,
    run_responses_retrieval,
};
pub use state::{RESPONSES_STATE_KIND, RESPONSES_STATE_VERSION, ResponsesState};
pub use stream::{
    ResponsesEventPolicy, ResponsesFamilySseDecoder, ResponsesFamilyStreamError,
    ResponsesFamilyStreamEvent, ResponsesJsonPolicy, ResponsesStreamCapabilities,
    ResponsesStreamDialectData, ResponsesStreamEventKind,
};
pub use wire_accounting::{ResponsesWireOccurrence, ResponsesWireOccurrenceCounts};

#[cfg(test)]
mod host_pins {
    use super::ResponsesResponseStatus;

    #[test]
    fn completed_status_is_terminal() {
        assert!(ResponsesResponseStatus::Completed.is_terminal());
        assert_eq!(
            ResponsesResponseStatus::parse("completed"),
            ResponsesResponseStatus::Completed
        );
    }
}
