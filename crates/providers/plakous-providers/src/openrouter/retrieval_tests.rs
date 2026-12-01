#![allow(clippy::expect_used, reason = "fixed literal fixtures")]

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::Duration;

use crate::exchange::attempt::Jitter;
use crate::transport::Limits;
use plakous_model::{ModelId, Timestamp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::openrouter::{
    ApiKey, OpenRouterChatEndpointCandidate, OpenRouterOrigin, OpenRouterToolChoiceModes,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn route(retention: OpenRouterRetentionPolicy) -> TestResult<OpenRouterChatRoute> {
    Ok(OpenRouterChatRoute::new_local_fixture_with_retention(
        Arc::new(crate::openrouter::static_openrouter_api_key_source(
            ApiKey::new("offline-retrieval-key")?,
            "offline-account",
            "offline-authority",
        )?),
        OpenRouterOrigin::new("https://127.0.0.1:18443")?,
        retention,
    )?
    .with_plak_attribution()?
    .with_clock(Arc::new(plakous_model::FixedClock::new(Timestamp::new(
        crate::openrouter::chat::OPENROUTER_CHAT_REVIEWED_AT + 60,
        0,
    )?))))
}

fn facts(efforts: &[&str], default_enabled: bool, mandatory: bool) -> OpenRouterReasoningFacts {
    OpenRouterReasoningFacts {
        supported_efforts: Some(efforts.iter().map(|effort| (*effort).to_owned()).collect()),
        default_effort: None,
        default_enabled,
        supports_max_tokens: false,
        mandatory,
    }
}

fn evidence(
    route: &OpenRouterChatRoute,
    reasoning: Option<OpenRouterReasoningFacts>,
) -> TestResult<OpenRouterChatModelEvidence> {
    let parameters = BTreeSet::from(["max_tokens", "reasoning"].map(str::to_owned));
    let now = route.clock.now();
    Ok(OpenRouterChatModelEvidence::from_authenticated_discovery(
        ModelId::new("vendor/model")?,
        route.identity(),
        crate::openrouter::chat::OpenRouterChatDiscovery {
            endpoints: vec![OpenRouterChatEndpointCandidate {
                endpoint: "provider/first".to_owned(),
                provider_name: "First".to_owned(),
                supported_parameters: parameters.clone(),
                context_length: Some(131_072),
                max_prompt_tokens: Some(100_000),
                max_completion_tokens: Some(65_536),
                tool_choice: OpenRouterToolChoiceModes::default(),
                supports_implicit_caching: false,
            }],
            model_supported_parameters: parameters,
            reasoning,
            context_length: 131_072,
            image_input: false,
            observed_at: now,
            expires_at: Timestamp::new(now.seconds() + 3_600, 0)?,
        },
    )?)
}

fn retrieval(reasoning: Option<OpenRouterReasoningFacts>) -> TestResult<OpenRouterRetrieval> {
    let route = route(OpenRouterRetentionPolicy::strict())?;
    let evidence = evidence(&route, reasoning)?;
    Ok(OpenRouterRetrieval::new(
        route,
        evidence,
        Client::new_http1(Limits::default())?,
    )?)
}

#[test]
fn lowest_reasoning_follows_the_model_facts() {
    assert_eq!(lowest_reasoning(None), ChatRetrievalReasoning::Omit);
    assert_eq!(
        lowest_reasoning(Some(&facts(&["low"], false, false))),
        ChatRetrievalReasoning::Omit
    );
    assert_eq!(
        lowest_reasoning(Some(&facts(&["low"], true, false))),
        ChatRetrievalReasoning::Disabled
    );
    assert_eq!(
        lowest_reasoning(Some(&facts(&["high", "minimal", "medium"], true, true))),
        ChatRetrievalReasoning::Lowest("minimal")
    );
    assert_eq!(
        lowest_reasoning(Some(&facts(&[], true, true))),
        ChatRetrievalReasoning::Omit
    );
}

/// Accepts one request, records its head and body, and answers with `response`.
async fn peer(response: String) -> TestResult<(Origin, Arc<Mutex<Option<String>>>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let origin = Origin::loopback_http(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        listener.local_addr()?.port(),
    )?;
    let recorded = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&recorded);
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let Ok(read) = stream.read(&mut chunk).await else {
                return;
            };
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer).into_owned();
            let Some(end) = text.find("\r\n\r\n") else {
                continue;
            };
            let length = text[..end]
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length:").map(str::to_owned))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                if let Ok(mut slot) = sink.lock() {
                    *slot = Some(text);
                }
                break;
            }
        }
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });
    Ok((origin, recorded))
}

fn answered() -> String {
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Rust 1.99.\",",
        "\"annotations\":[{\"type\":\"url_citation\",\"url_citation\":{\"url\":\"https://blog.rust-lang.org/\",",
        "\"title\":\"Rust Blog\",\"content\":\"snippet\"}}]},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":40,\"completion_tokens\":5,\"total_tokens\":45}}\n\n",
        "data: [DONE]\n\n",
    );
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn a_side_request_carries_the_route_key_and_attribution() -> TestResult {
    let (origin, recorded) = peer(answered()).await?;
    let retrieval = retrieval(None)?
        .with_dial_origin(origin)
        .with_limits(ChatRetrievalLimits {
            exchange_timeout: Duration::from_secs(10),
            jitter: Some(Jitter::SHORTEST),
        });
    let request = retrieval.request("rust", Vec::new(), Vec::new());
    let outcome = retrieval
        .retrieve(&request, &CancellationToken::new())
        .await?;
    assert_eq!(outcome.text, "Rust 1.99.");
    assert_eq!(outcome.sources[0].url, "https://blog.rust-lang.org/");
    assert_eq!(outcome.usage.input_tokens, 40);
    let sent = recorded
        .lock()
        .map_err(|_| "poisoned")?
        .clone()
        .ok_or("no request")?;
    let head = sent.to_ascii_lowercase();
    assert!(head.starts_with("post /api/v1/chat/completions "));
    assert!(head.contains("authorization: bearer offline-retrieval-key\r\n"));
    assert!(head.contains("x-openrouter-title: plak\r\n"));
    assert!(sent.ends_with(&String::from_utf8(request.body()?)?));
    Ok(())
}

struct At(Timestamp);

impl Clock for At {
    fn now(&self) -> Timestamp {
        self.0
    }
}

#[tokio::test]
async fn admission_is_revalidated_before_every_physical_request() -> TestResult {
    let mut expired = retrieval(None)?;
    expired.clock = Arc::new(At(Timestamp::new(
        expired.evidence.expires_at().seconds(),
        0,
    )?));
    let request = expired.request("rust", Vec::new(), Vec::new());
    let error = expired
        .retrieve(&request, &CancellationToken::new())
        .await
        .err()
        .ok_or("stale evidence dispatched")?;
    assert_eq!(error.kind(), ChatRetrievalErrorKind::Unauthorized);

    let mut rotated = retrieval(None)?;
    rotated.generation = OpenRouterKeyGeneration::from_generation_binding(
        crate::auth::api_key::CredentialProviderTag::OpenRouterPlatform,
        rotated.generation.authority().clone(),
        b"rotated",
    )?;
    let error = rotated
        .retrieve(&request, &CancellationToken::new())
        .await
        .err()
        .ok_or("a rotated credential dispatched")?;
    assert_eq!(error.kind(), ChatRetrievalErrorKind::Unauthorized);
    assert!(error.message().contains("credential changed"));
    Ok(())
}
