//! The provider parity oracle: byte-level goldens recorded against the
//! current routes, which every later provider change must keep.
//!
//! Request parity drives each route's public constructor through a fixed
//! set of plans against a loopback peer and records every request it sends:
//! the exact request line, each header in sent order (credential values
//! replaced by their header name) and the body bytes. Stream parity feeds
//! every checked-in `.sse` fixture through the decoder a route uses and
//! records the `ModelEvent` sequence and the terminal `ModelResponse`.
//!
//! Goldens live under `goldens/`; see [`golden`] for normalization and
//! blessing.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "golden fixtures construct literal values"
)]

mod canon;
mod configured;
mod golden;
mod oauth;
mod peer;
mod plans;
mod replies;
mod routes;
mod sse;
mod stream;

use std::fmt::Write as _;

use futures_util::StreamExt as _;
use plakous_model::{
    ActiveFamilyArtifact, BranchId, CancellationToken, ConfiguredLanguageModel, ModelCacheAffinity,
    ModelCallContext, ModelError, ModelEvent, ModelPreparationContext, ModelRequest, ModelResponse,
    SessionId, Timestamp, ValidationMode,
};

use plans::Plan;
use routes::Route;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Why a turn ended before its stream completed.
enum Stop {
    /// Refused before anything was sent, at the named stage, with the
    /// refusal's safe message.
    Refused(&'static str, String),
    /// The stream ended in an error.
    Failed(ModelError),
}

/// Runs one prepared turn to its terminal.
async fn execute(
    configured: &ConfiguredLanguageModel,
    request: ModelRequest,
    active: Option<ActiveFamilyArtifact>,
    now: Timestamp,
) -> Result<(Vec<ModelEvent>, ModelResponse), Stop> {
    let attempt = request.metadata().attempt_id();
    let plan = configured
        .registered()
        .descriptor()
        .validate_request(request, ValidationMode::Strict)
        .map_err(|error| Stop::Refused("validation", error.to_string()))?;
    let model = configured.model();
    let authority = model
        .clone()
        .revalidate_runtime_authority(now)
        .await
        .map_err(|error| Stop::Refused("authority", error.to_string()))?;
    let mut context = ModelPreparationContext::new(authority, now).with_cache_affinity(affinity()?);
    if let Some(active) = active {
        context = context.with_active_family_artifact(active);
    }
    let prepared = model
        .prepare_call(plan, context)
        .map_err(|error| Stop::Refused("preparation", error.to_string()))?;
    let mut stream = prepared
        .start(ModelCallContext::new(
            attempt,
            CancellationToken::new(),
            None,
        ))
        .await
        .map_err(Stop::Failed)?;
    let mut events = Vec::new();
    let mut terminal = None;
    while let Some(event) = stream.next().await {
        let event = event.map_err(Stop::Failed)?;
        if let ModelEvent::ResponseCompleted(response) = &event {
            terminal = Some(response.clone());
        }
        events.push(event);
    }
    terminal
        .map(|terminal| (events, terminal))
        .ok_or_else(|| Stop::Refused("terminal", "the stream ended without a response".to_owned()))
}

/// The fixed session, branch and cache epoch the runtime would bind every
/// turn of one session to.
fn affinity() -> Result<ModelCacheAffinity, Stop> {
    let id = |value: &str| value.parse::<uuid::Uuid>().map_err(|_| ());
    let build = || -> Result<ModelCacheAffinity, ()> {
        ModelCacheAffinity::from_runtime_entropy(
            SessionId::try_from(id("00000000-0000-4000-8000-0000000005e5")?).map_err(|_| ())?,
            BranchId::try_from(id("00000000-0000-4000-8000-0000000000b1")?).map_err(|_| ())?,
            0,
            [7; 32],
        )
        .map_err(|_| ())
    };
    build().map_err(|()| Stop::Refused("affinity", "fixed cache affinity is invalid".to_owned()))
}

/// The replay artifact a terminal offers the next turn, as the runtime keeps it.
fn active_artifact(terminal: &ModelResponse) -> TestResult<Option<ActiveFamilyArtifact>> {
    let Some(candidate) = terminal.family_artifact_candidate() else {
        return Ok(None);
    };
    Ok(Some(ActiveFamilyArtifact::new(
        candidate.family(),
        candidate.schema_revision(),
        candidate.codec_revision(),
        candidate.binding(),
        candidate.bytes().to_vec(),
    )?))
}

/// Runs `plan` on `route` and returns its request golden.
async fn request_golden(route: Route, plan: Plan) -> TestResult<String> {
    let replies = plan.replies();
    let peer = route
        .peer(replies.iter().map(|reply| route.body(reply)).collect())
        .await?;
    let mut outcomes = String::new();
    match route.configure(plan, &peer).await {
        Err(error) => {
            let _ = writeln!(outcomes, "configuration refused: {error}");
        }
        Ok(configured) => {
            let mut history = plan.history()?;
            let mut active = None;
            for turn in 0..replies.len() {
                let request =
                    plan.request(&configured, history.clone(), turn as u128, route.now())?;
                match execute(&configured, request, active.take(), route.now()).await {
                    Err(Stop::Refused(stage, message)) => {
                        let _ =
                            writeln!(outcomes, "turn {}: refused at {stage}: {message}", turn + 1);
                        break;
                    }
                    Err(Stop::Failed(error)) => {
                        let _ = writeln!(
                            outcomes,
                            "turn {}: failed: {:?}: {}",
                            turn + 1,
                            error.kind(),
                            error.message()
                        );
                        break;
                    }
                    Ok((_, terminal)) => {
                        let _ = writeln!(
                            outcomes,
                            "turn {}: completed: {:?}",
                            turn + 1,
                            terminal.finish().reason()
                        );
                        active = active_artifact(&terminal)?;
                        history = Plan::next_history(history, terminal.output(), turn as u128)?;
                    }
                }
            }
        }
    }
    let mut golden = golden::requests(&peer.take(), route.secrets())?;
    golden.push_str("=== outcome\n");
    golden.push_str(&outcomes);
    Ok(golden)
}

async fn route_parity(route: Route) -> TestResult {
    let mut failures = Vec::new();
    for plan in Plan::ALL {
        let golden = request_golden(route, plan).await?;
        let path = format!("requests/{}/{}.txt", route.name(), plan.name());
        if let Err(error) = golden::check(&path, &golden) {
            failures.push(error.to_string());
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n\n").into())
    }
}

#[tokio::test]
async fn anthropic_api_request_parity() -> TestResult {
    route_parity(Route::AnthropicApi).await
}

#[tokio::test]
async fn openai_platform_request_parity() -> TestResult {
    route_parity(Route::OpenAiPlatform).await
}

#[tokio::test]
async fn xai_api_request_parity() -> TestResult {
    route_parity(Route::XaiApi).await
}

#[tokio::test]
async fn openrouter_chat_request_parity() -> TestResult {
    route_parity(Route::OpenRouterChat).await
}

#[tokio::test]
async fn openrouter_responses_request_parity() -> TestResult {
    route_parity(Route::OpenRouterResponses).await
}

#[tokio::test]
async fn openrouter_messages_request_parity() -> TestResult {
    route_parity(Route::OpenRouterMessages).await
}

#[tokio::test]
async fn openai_compat_request_parity() -> TestResult {
    route_parity(Route::OpenAiCompat).await
}

#[tokio::test]
async fn claude_oauth_request_parity() -> TestResult {
    route_parity(Route::ClaudeOAuth).await
}
