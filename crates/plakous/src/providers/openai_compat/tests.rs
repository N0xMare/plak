use std::io;
use std::num::NonZeroU32;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::agent::{
    AgentBuilder, AgentRequestPolicy, GenerationLimits, ReasoningPolicy, TurnResultOutcome,
};
use crate::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRegistryBuilder,
    WorkspacePolicy,
};
use plakous_model::{
    ConfiguredTool, ContentBlock, LocalDurabilityDisposition, ModelErrorKind, ModelHttpStatus,
    ToolCallerDisposition, ToolConcurrency, ToolDefinition, ToolEffect, ToolExecutionDisposition,
    ToolInputContract, ToolName, ToolOutputContract,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MODEL: &str = "local-model:latest";
const OUTPUT: NonZeroU32 = NonZeroU32::MIN.saturating_add(255);

#[test]
fn endpoint_validation_admits_loopback_and_private_literals_and_preserves_the_base_path()
-> TestResult {
    let ipv6 = Endpoint::parse("http://[::1]:8080/api/v1/")?;
    assert_eq!(ipv6, Endpoint::parse("http://[::1]:8080/api/v1")?);
    assert!(Endpoint::parse("https://192.168.0.2/v1").is_ok());
    for (base, pinned) in [
        (
            "http://127.0.0.1/v1",
            "http://127.0.0.1:80/v1/chat/completions",
        ),
        (
            "http://192.168.0.2:8080/v1",
            "http://192.168.0.2:8080/v1/chat/completions",
        ),
        (
            "http://10.0.0.7:8000",
            "http://10.0.0.7:8000/chat/completions",
        ),
        (
            "http://172.20.1.9:11434/v1/",
            "http://172.20.1.9:11434/v1/chat/completions",
        ),
        (
            "http://100.101.102.103:8080/v1",
            "http://100.101.102.103:8080/v1/chat/completions",
        ),
        (
            "http://[fd7a:115c:a1e0::53]:8080/v1",
            "http://[fd7a:115c:a1e0::53]:8080/v1/chat/completions",
        ),
        (
            "https://llm.example.test/v1",
            "https://llm.example.test/v1/chat/completions",
        ),
    ] {
        assert_eq!(Endpoint::parse(base)?.request_url(), pinned, "{base}");
    }
    for refused in [
        "http://localhost/v1",
        "http://llm.internal:8080/v1",
        "http://127.0.0.2/v1",
        "http://8.8.8.8:8080/v1",
        "http://172.32.0.1:8080/v1",
        "http://100.128.0.1:8080/v1",
        "http://169.254.169.254/v1",
        "http://192.168.000.2:8080/v1",
        "http://[2001:4860:4860::8888]:8080/v1",
        "http://[fe80::1]:8080/v1",
        "http://[fd00:ec2::254]/v1",
        "http://[FD7A:115C:A1E0::53]:8080/v1",
        "http://[::ffff:127.0.0.1]/v1",
        "http://[::ffff:192.168.0.2]:8080/v1",
        "http://127.0.0.1:0/v1",
        "http://192.168.0.2:0/v1",
        "https://example.test:0/v1",
        "https://example.test/../v1",
        "https://example.test/v1?q=1",
        "https://example.test/v1#x",
        "https://user@example.test/v1",
        "http://user@192.168.0.2:8080/v1",
        "https://example.test/%2e%2e/v1",
    ] {
        assert!(Endpoint::parse(refused).is_err(), "{refused}");
    }
    // One exact POST URL has one pin digest; another URL has another.
    let lan = Endpoint::parse("http://192.168.0.2:8080/v1")?;
    assert_eq!(
        lan.pin_binding(),
        Endpoint::parse("http://192.168.0.2:8080/v1/")?.pin_binding()
    );
    assert_ne!(
        lan.pin_binding(),
        Endpoint::parse("http://192.168.0.2:8081/v1")?.pin_binding()
    );
    Ok(())
}

#[cfg(feature = "store")]
#[tokio::test]
async fn compatible_exact_reopen_refuses_changed_endpoint_profile_window_or_key() -> TestResult {
    use crate::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, OpenSessionOutcome,
        OpenSessionRequest, SessionBackend, SessionOperationId, SessionRuntimeBinding,
    };

    let root = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(root.path(), ".")?);
    let policy = AgentRequestPolicy::new(
        GenerationLimits::new(Some(OUTPUT), Vec::new())?,
        ReasoningPolicy::Disabled,
    );
    let baseline_url = "http://127.0.0.1:8080/v1";
    let baseline_profile = ChatProfile::default();
    let configure = |url: &str, window, profile, key| -> TestResult<_> {
        Ok(
            ChatClient::connect(Endpoint::parse(url)?, Some(ApiKey::new(key)?))?.configure(
                MODEL,
                window,
                OUTPUT,
                profile,
                Vec::new(),
                LocalDurabilityDisposition::Ephemeral,
            )?,
        )
    };
    let runtime = |configured| {
        SessionRuntimeBinding::new(
            AgentBuilder::new(
                configured,
                ToolRegistryBuilder::default().freeze(),
                Arc::clone(&workspace),
            )
            .request_policy(policy.clone()),
        )
    };
    let original = || configure(baseline_url, 16_384, baseline_profile, "fixture-one");
    let configured = original()?;
    let effective = configured.configuration().effective();
    let identity = effective.identity();
    let account = effective.authority().account_binding();
    let credential = effective.authority().credential_authority_binding();
    let sessions = AgentSessions::new(SessionBackend::memory()?)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:compatible")?,
            runtime(configured),
        ))
        .await?;
    let locator = session.release().await?;

    let reasoning = ChatProfile {
        reasoning_field: true,
        ..baseline_profile
    };
    let strict = ChatProfile {
        strict_tool_schemas: true,
        ..baseline_profile
    };
    for (axis, url, window, profile, key) in [
        (
            "host",
            "http://[::1]:8080/v1",
            16_384,
            baseline_profile,
            "fixture-one",
        ),
        (
            "port",
            "http://127.0.0.1:8081/v1",
            16_384,
            baseline_profile,
            "fixture-one",
        ),
        (
            "path",
            "http://127.0.0.1:8080/other",
            16_384,
            baseline_profile,
            "fixture-one",
        ),
        (
            "window",
            baseline_url,
            32_768,
            baseline_profile,
            "fixture-one",
        ),
        ("reasoning", baseline_url, 16_384, reasoning, "fixture-one"),
        ("strict", baseline_url, 16_384, strict, "fixture-one"),
        ("key", baseline_url, 16_384, baseline_profile, "fixture-two"),
    ] {
        let changed = configure(url, window, profile, key)?;
        let effective = changed.configuration().effective();
        assert_ne!(effective.identity(), identity, "{axis}");
        if matches!(axis, "host" | "port" | "path") {
            assert_ne!(effective.authority().account_binding(), account, "{axis}");
        }
        if matches!(axis, "host" | "port" | "path" | "key") {
            assert_ne!(
                effective.authority().credential_authority_binding(),
                credential,
                "{axis}"
            );
        }
        let Err(error) = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new(format!("open:{axis}"))?,
                locator,
                runtime(changed),
            ))
            .await
        else {
            panic!("exact open accepted a changed {axis}");
        };
        assert!(error.binding_change().is_some(), "{axis}: {error}");
    }
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:unchanged")?,
            locator,
            runtime(original()?),
        ))
        .await?
    else {
        return Err("unchanged exact binding did not reopen".into());
    };
    session.release().await?;
    Ok(())
}

struct Lookup;

impl ToolExecutor for Lookup {
    fn execute(self: Arc<Self>, _: ToolInvocation, _: ToolContext) -> ToolFuture {
        Box::pin(async { ToolOutcome::success_text("fixture result") })
    }
}

fn registry() -> TestResult<crate::tools::FrozenToolRegistry> {
    let mut registry = ToolRegistryBuilder::default();
    registry.register(ToolRegistration::new(
        RegisteredToolId::new("fixture.lookup")?,
        ToolExecutorId::new("fixture.lookup.v1")?,
        ToolExecutorBindingIdentity::new(1, &[b"fixture.lookup.v1"])?,
        ToolDefinition::new(
            ToolName::new("lookup")?,
            "1.0.0",
            "Read one test entry.",
            ToolInputContract::structured(json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object", "properties": {"key": {"type": "string"}},
                "required": ["key"], "additionalProperties": false
            }))?,
            ToolOutputContract::utf8(256)?,
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )?,
        Arc::new(Lookup),
    ))?;
    Ok(registry.freeze())
}

async fn exchange(
    mut socket: TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    expect_authorization: bool,
) -> TestResult<(String, Value)> {
    let mut reader = BufReader::new(&mut socket);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let mut length = None;
    let mut authorization = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Err("unexpected request EOF".into());
        }
        if line == "\r\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = Some(value.trim().parse()?);
        }
        authorization |= lower.starts_with("authorization:");
    }
    assert_eq!(authorization, expect_authorization);
    let mut request_body = vec![0; length.ok_or("missing body length")?];
    reader.read_exact(&mut request_body).await?;
    let headers = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    socket.write_all(headers.as_bytes()).await?;
    for part in body.as_bytes().chunks(137) {
        socket.write_all(part).await?;
        tokio::task::yield_now().await;
    }
    Ok((request_line, serde_json::from_slice(&request_body)?))
}

fn sse(delta: &Value, finish: &str, terminal_usage: bool) -> String {
    let frame = |choices: Value, usage: Option<Value>| {
        let mut chunk = json!({
            "id": "response-fixture", "object": "chat.completion.chunk", "created": 1_700_000_000,
            "model": MODEL, "choices": choices,
        });
        if let Some(usage) = usage {
            chunk["usage"] = usage;
        }
        format!("data: {chunk}\n\n")
    };
    [
        frame(json!([{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}]), None),
        frame(json!([{"index": 0, "delta": delta, "finish_reason": null}]), None),
        frame(json!([{"index": 0, "delta": {}, "finish_reason": finish}]),
            terminal_usage.then(|| json!({"prompt_tokens": 17, "completion_tokens": 4, "total_tokens": 21}))),
        "data: [DONE]\n\n".to_owned(),
    ].concat()
}

fn build(
    client: &ChatClient,
    root: &std::path::Path,
    profile: ChatProfile,
    tools: bool,
    context_window: u64,
) -> TestResult<crate::agent::Agent> {
    let registry = if tools {
        registry()?
    } else {
        ToolRegistryBuilder::default().freeze()
    };
    let tools = registry
        .definitions()
        .iter()
        .cloned()
        .map(|definition| {
            ConfiguredTool::new(
                definition,
                ToolExecutionDisposition::Local,
                ToolCallerDisposition::DirectOnly,
            )
        })
        .collect();
    let configured = client.configure(
        MODEL,
        context_window,
        OUTPUT,
        profile,
        tools,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    let contract = configured
        .configuration()
        .effective()
        .descriptor()
        .context_contract()
        .ok_or("missing context contract")?;
    assert_eq!(
        contract.capacity().rule().input_ceiling(),
        context_window - u64::from(OUTPUT.get())
    );
    Ok(AgentBuilder::new(
        configured,
        registry,
        Arc::new(WorkspacePolicy::host(root, ".")?),
    )
    .request_policy(AgentRequestPolicy::new(
        GenerationLimits::new(Some(OUTPUT), Vec::new())?,
        ReasoningPolicy::Disabled,
    ))
    .build()?)
}

async fn listener(authenticated: bool) -> TestResult<(TcpListener, ChatClient)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let endpoint = Endpoint::parse(&format!("http://{address}/api/v1"))?;
    let key = authenticated
        .then(|| ApiKey::new(format!("fixture-{}", address.port())))
        .transpose()?;
    Ok((listener, ChatClient::connect(endpoint, key)?))
}

#[test]
fn streamed_tool_round_and_reasoning_follow_the_selected_profile() -> TestResult {
    crate::application::ApplicationExecutor::new()?.block_on(async {
        for enabled in [false, true] {
            let (listener, client) = listener(enabled).await?;
            let server = tokio::spawn(async move {
                let tool_delta = json!({"tool_calls": [{
                    "index": 0, "id": "call-fixture", "type": "function",
                    "function": {"name": "lookup", "arguments": "{\"key\":\"example\"}"},
                }]});
                let (socket, _) = listener.accept().await?;
                let (line, request) = exchange(
                    socket,
                    200,
                    "text/event-stream",
                    &sse(&tool_delta, "tool_calls", true),
                    enabled,
                )
                .await?;
                assert_eq!(line, "POST /api/v1/chat/completions HTTP/1.1\r\n");
                assert_eq!(request["model"], MODEL);
                assert_eq!(request["max_tokens"], 256);
                let function = &request["tools"][0]["function"];
                if enabled {
                    assert_eq!(function["strict"], true);
                } else {
                    assert!(function.get("strict").is_none());
                }
                assert_eq!(function["parameters"]["type"], "object");
                let (socket, _) = listener.accept().await?;
                let delta =
                    json!({"content": "fixture answer", "reasoning_content": "fixture reasoning"});
                let (_, request) = exchange(
                    socket,
                    200,
                    "text/event-stream",
                    &sse(&delta, "stop", enabled),
                    enabled,
                )
                .await?;
                let messages = request["messages"].as_array().ok_or("expected messages")?;
                assert!(
                    messages.iter().any(
                        |entry| entry["role"] == "tool" && entry["content"] == "fixture result"
                    )
                );
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            });
            // Keep the directory while the agent holds the workspace.
            let directory = tempfile::tempdir()?;
            let agent = build(
                &client,
                &directory.path().canonicalize()?,
                ChatProfile {
                    reasoning_field: enabled,
                    strict_tool_schemas: enabled,
                },
                true,
                32_768,
            )?;
            let result = agent.prompt("read one test entry").await?.result().await?;
            agent.shutdown().await?;
            let TurnResultOutcome::Completed(response) = result.outcome() else {
                return Err(format!("turn did not complete: {:?}", result.outcome()).into());
            };
            assert_eq!(response.usage().is_some(), enabled);
            let blocks: Vec<_> = response
                .output()
                .iter()
                .flat_map(plakous_model::ConversationItem::blocks)
                .collect();
            assert!(blocks.iter().any(
                |block| matches!(block, ContentBlock::Text(text) if text.text() == "fixture answer")
            ));
            assert_eq!(
                blocks
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Reasoning(_))),
                enabled
            );
            server.await??;
        }
        Ok(())
    })?
}

#[test]
fn http_refusal_is_typed_and_does_not_report_the_body() -> TestResult {
    crate::application::ApplicationExecutor::new()?.block_on(async {
        let (listener, client) = listener(true).await?;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            exchange(
                socket,
                401,
                "application/json",
                r#"{"error":{"message":"private upstream detail"}}"#,
                true,
            )
            .await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        });
        let directory = tempfile::tempdir()?;
        let agent = build(
            &client,
            &directory.path().canonicalize()?,
            ChatProfile::default(),
            false,
            32_768,
        )?;
        let result = agent.prompt("hello").await?.result().await?;
        agent.shutdown().await?;
        let TurnResultOutcome::Failed(error) = result.outcome() else {
            return Err(io::Error::other("expected authentication refusal").into());
        };
        assert_eq!(error.model_kind(), Some(ModelErrorKind::Authentication));
        assert_eq!(
            error
                .model_context()
                .and_then(plakous_model::ModelErrorContext::http_status)
                .map(ModelHttpStatus::get),
            Some(401)
        );
        assert!(!format!("{error:?}").contains("private upstream detail"));
        server.await??;
        Ok(())
    })?
}

#[test]
fn context_override_refuses_overbound_input_before_dispatch() -> TestResult {
    crate::application::ApplicationExecutor::new()?.block_on(async {
        let (listener, client) = listener(false).await?;
        let directory = tempfile::tempdir()?;
        let agent = build(&client, &directory.path().canonicalize()?, ChatProfile::default(), false, 1024)?;
        let result = agent.prompt("fixture input ".repeat(300)).await?.result().await?;
        agent.shutdown().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Failed(error) if error.model_kind() == Some(ModelErrorKind::ContextLimit)));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept()).await.is_err());
        Ok(())
    })?
}

/// A whole turn through a credential gateway to a compatible Chat server:
/// the route holds only a custodied placeholder; the gateway checks the
/// exact POST pin and fills the bearer it holds, or drops the header when
/// the endpoint takes none.
#[cfg(feature = "gateway")]
mod through_gateway {
    use std::sync::Mutex;

    use plakous_providers::auth::custody::{
        CustodyError, CustodySlot, KeyHeaderForm, KeyInjection, KeySource, LocalKey,
        LocalKeyCustodian, LocalKeyStore,
    };

    use super::*;
    use crate::gateway::GatewayCustody;
    use crate::gateway::server::{InProcessGateway, LocalCustody, http1_upstream, new_instance};

    const ACCOUNT: &str = "openai-compat";

    struct Keys(Mutex<Option<&'static str>>);

    impl LocalKeyStore for Keys {
        fn key(&self, _slot: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
            let stored = *self.0.lock().map_err(|_| CustodyError::Store)?;
            stored
                .map(|key| {
                    Ok(LocalKey {
                        key: ApiKey::new(key).map_err(|_| CustodyError::Store)?,
                        source: KeySource::File,
                        env_var: None,
                    })
                })
                .transpose()
        }
    }

    fn injection(kind: &str) -> Option<KeyInjection> {
        (kind == ACCOUNT).then_some(KeyInjection {
            provider: plakous_providers::auth::api_key::CredentialProviderTag::OpenAiCompat,
            header: "authorization",
            form: KeyHeaderForm::Bearer,
        })
    }

    fn headers(kind: &str) -> Option<&'static [&'static str]> {
        (kind == ACCOUNT).then_some(&["authorization"])
    }

    /// A gateway pinning `pinned`, holding `keys`.
    fn gateway(pinned: &Endpoint, keys: Arc<Keys>) -> TestResult<GatewayCustody> {
        let custodian = Arc::new(LocalKeyCustodian::new(keys, injection).with_optional_key());
        let custody = LocalCustody::new(new_instance().ok_or("no gateway instance")?)
            .with_exact_post(
                ACCOUNT,
                custodian,
                pinned.request_url(),
                pinned.pin_binding(),
                &["authorization"],
            );
        Ok(GatewayCustody::connect(
            InProcessGateway::endpoint(custody, http1_upstream()?),
            None,
            headers,
        )?)
    }

    async fn turn(client: &ChatClient, listener: TcpListener, bearer: Option<&str>) -> TestResult {
        let expected = bearer.map(|key| format!("authorization: Bearer {key}\r\n"));
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            // Read the head, so the exact credential header is observed.
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0_u8; 1];
                socket.read_exact(&mut byte).await?;
                head.push(byte[0]);
            }
            let head = String::from_utf8(head)?;
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().to_owned())
                })
                .ok_or("missing body length")?
                .parse()?;
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await?;
            let reply = sse(&json!({"content": "fixture answer"}), "stop", true);
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                )
                .await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                head,
                serde_json::from_slice::<Value>(&body)?,
            ))
        });
        let directory = tempfile::tempdir()?;
        let agent = build(
            client,
            &directory.path().canonicalize()?,
            ChatProfile::default(),
            false,
            32_768,
        )?;
        let result = agent.prompt("hello local model").await?.result().await?;
        agent.shutdown().await?;
        let TurnResultOutcome::Completed(response) = result.outcome() else {
            return Err(format!("turn did not complete: {:?}", result.outcome()).into());
        };
        assert!(
            response
                .output()
                .iter()
                .flat_map(plakous_model::ConversationItem::blocks)
                .any(|block| matches!(block, ContentBlock::Text(text) if text.text() == "fixture answer"))
        );
        let (head, request) = server.await??;
        assert!(head.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert_eq!(request["model"], MODEL);
        let head = head.to_ascii_lowercase();
        match expected {
            Some(header) => assert!(head.contains(&header.to_ascii_lowercase()), "{head}"),
            None => assert!(!head.contains("authorization"), "{head}"),
        }
        // The placeholder never leaves the gateway.
        assert!(!head.contains("plak-custodied"));
        Ok(())
    }

    #[test]
    fn a_gateway_relays_a_turn_with_its_bearer_or_without_one() -> TestResult {
        crate::application::ApplicationExecutor::new()?.block_on(async {
            for bearer in [None, Some("synthetic-local-key")] {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
                let endpoint = Endpoint::parse(&format!("http://{}/v1", listener.local_addr()?))?;
                let gateway = gateway(&endpoint, Arc::new(Keys(Mutex::new(bearer))))?;
                let client = connect_gateway(
                    &gateway,
                    Arc::new(plakous_model::SystemClock),
                    endpoint,
                    ACCOUNT,
                )
                .await?;
                turn(&client, listener, bearer).await?;
            }
            Ok(())
        })?
    }

    #[test]
    fn a_route_refuses_a_gateway_that_pins_another_endpoint_or_changed_its_key() -> TestResult {
        crate::application::ApplicationExecutor::new()?.block_on(async {
            let clock =
                || -> Arc<dyn plakous_model::Clock> { Arc::new(plakous_model::SystemClock) };
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let endpoint = Endpoint::parse(&format!("http://{}/v1", listener.local_addr()?))?;
            let keys = Arc::new(Keys(Mutex::new(None)));
            let gateway = gateway(&endpoint, Arc::clone(&keys))?;
            // The home names a LAN server the gateway does not pin.
            let other = Endpoint::parse("http://192.168.50.3:8080/v1")?;
            assert!(matches!(
                connect_gateway(&gateway, clock(), other, ACCOUNT).await,
                Err(BuildError::Credential)
            ));
            assert!(matches!(
                connect_gateway(&gateway, clock(), endpoint.clone(), "openai-compat/work").await,
                Err(BuildError::Credential)
            ));
            // A route prepared without a key is not sent once one is stored.
            let client = connect_gateway(&gateway, clock(), endpoint, ACCOUNT).await?;
            *keys.0.lock().map_err(|_| "poisoned")? = Some("synthetic-local-key");
            let directory = tempfile::tempdir()?;
            let agent = build(
                &client,
                &directory.path().canonicalize()?,
                ChatProfile::default(),
                false,
                32_768,
            )?;
            let result = agent.prompt("hello").await?.result().await?;
            agent.shutdown().await?;
            assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
            Ok(())
        })?
    }
}
