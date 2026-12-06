//! Provider-neutral Chat Completions protocol-family kernel.
//!
//! The kernel owns deterministic message lowering, the one-choice streaming
//! lifecycle, indexed local function calls, exact usage, and the bounded
//! turn retry of one logical attempt. Dialects own routes,
//! authorization, headers, and provider errors.

#![allow(
    clippy::doc_markdown,
    reason = "closed protocol vocabulary and explicit attempt authority"
)]

mod attempt;
mod http;
mod request;
#[cfg(not(target_arch = "wasm32"))]
mod retrieval;
mod stream;

pub use attempt::{
    CHAT_FAMILY_LEDGER_POLICY, ChatAttempt, ChatAttemptBinding, ChatAttemptError,
    ChatAttemptEventReceiver, ChatAttemptProtocolError, ChatAttemptResponse, ChatOperationBinding,
    ChatPhysicalRequestBinding, ChatWire, call_chat_operation,
};
pub use http::{
    ChatHttpAttemptService, ChatHttpErrorHead, ChatHttpHooks, ChatHttpResponseHead, ChatHttpSafety,
    PreparedChatHttpOperation,
};
pub use request::{
    CHAT_REPLAY_SCHEMA_REVISION, ChatDisabledReasoningWire, ChatOutputLimitField,
    ChatReasoningDetailReplayV1, ChatReasoningReplay, ChatReplayTargetV1, ChatRequestError,
    ChatRequestErrorKind, ChatRequestPlugin, ChatRequestPolicy, ChatRouterPolicy,
    LoweredChatRequest, OPENROUTER_DISABLE_CONTEXT_COMPRESSION_PLUGINS, lower_request,
};
#[cfg(not(target_arch = "wasm32"))]
pub use retrieval::{
    ChatRetrievalAuthorization, ChatRetrievalError, ChatRetrievalErrorKind, ChatRetrievalLimits,
    ChatRetrievalOutcome, ChatRetrievalReasoning, ChatRetrievalRequest, ChatRetrievalRouting,
    ChatRetrievalSource, ChatRetrievalTransport, ChatRetrievalUsage, run_chat_retrieval,
};
pub use stream::{
    ChatFinishReason, ChatStreamError, ChatStreamErrorKind, ChatStreamExtensions, ChatStreamLimits,
    ChatStreamProjector, ChatTerminalProjection, PreparedChatStreamBinding, ReasoningAliasPolicy,
};
