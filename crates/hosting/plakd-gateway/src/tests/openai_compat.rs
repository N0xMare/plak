//! The `openai-compat` account over the served gateway: `gateway.toml` names
//! one compatible Chat endpoint, the account is listed ready with or
//! without a key, and a relay reaches exactly that endpoint, with the stored
//! bearer or without a credential header.

use std::num::NonZeroU32;
use std::sync::Arc;

use plakous::agent::{
    AgentBuilder, AgentRequestPolicy, GenerationLimits, ReasoningPolicy, TurnResultOutcome,
};
use plakous::gateway::protocol::admin::{AccountStatusRow, AdminRequest, AdminResponse};
use plakous::gateway::protocol::facts::{CredentialStatus, KeySource};
use plakous::gateway::{GatewayCustody, GatewayEndpoint};
use plakous::model::{ContentBlock, LocalDurabilityDisposition, SystemClock};
use plakous::openai_compat::{BuildError, ChatClient, ChatProfile, Endpoint, connect_gateway};
use plakous::tools::{ToolRegistryBuilder, WorkspacePolicy};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::home;
use crate::tests::fixture::GatewayFixture;
use crate::{Composition, GatewayAddress, client};

const ACCOUNT: &str = "openai-compat";
const MODEL: &str = "local-model";

fn account() -> plakous::gateway::protocol::GatewayAccount {
    plakous::gateway::protocol::GatewayAccount::new(ACCOUNT).unwrap()
}

fn headers(kind: &str) -> Option<&'static [&'static str]> {
    (kind == ACCOUNT).then_some(&["authorization"])
}

fn custody(address: &GatewayAddress) -> GatewayCustody {
    let GatewayAddress::Unix(socket) = address else {
        panic!("the fixture serves a Unix socket");
    };
    GatewayCustody::connect(GatewayEndpoint::Unix(socket.clone()), None, headers).unwrap()
}

fn status(address: &GatewayAddress) -> Vec<AccountStatusRow> {
    let reply: AdminResponse = client::admin(
        address,
        None,
        &AdminRequest::Status {
            accounts: Vec::new(),
        },
    )
    .unwrap();
    let AdminResponse::Status { rows } = reply else {
        panic!("not a status reply: {reply:?}");
    };
    rows
}

fn listed(address: &GatewayAddress) -> Vec<String> {
    let reply: AdminResponse = client::admin(address, None, &AdminRequest::List {}).unwrap();
    let AdminResponse::Accounts { accounts } = reply else {
        panic!("not an accounts reply: {reply:?}");
    };
    accounts
        .iter()
        .map(|account| account.as_str().to_owned())
        .collect()
}

/// Serves one streamed completion and returns the request head it received.
async fn serve_one(listener: &TcpListener) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0_u8; 1];
        socket.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|value| value.trim().to_owned())
        })
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["model"], MODEL);
    assert_eq!(request["stream"], true);
    let chunk = |choices: serde_json::Value| {
        format!(
            "data: {}\n\n",
            serde_json::json!({
                "id": "chat-fixture", "object": "chat.completion.chunk", "created": 1,
                "model": MODEL, "choices": choices,
            })
        )
    };
    let reply = [
        chunk(serde_json::json!([{"index": 0, "delta": {"role": "assistant", "content": "local answer"}, "finish_reason": null}])),
        chunk(serde_json::json!([{"index": 0, "delta": {}, "finish_reason": "stop"}])),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    head
}

/// One agent turn on `client`; the completed turn's text.
async fn turn(client: &ChatClient, workspace: &std::path::Path) -> Result<String, String> {
    let output = NonZeroU32::new(256).unwrap();
    let configured = client
        .configure(
            MODEL,
            16_384,
            output,
            ChatProfile::default(),
            Vec::new(),
            LocalDurabilityDisposition::Ephemeral,
        )
        .map_err(|error| error.to_string())?;
    let agent = AgentBuilder::new(
        configured,
        ToolRegistryBuilder::default().freeze(),
        Arc::new(WorkspacePolicy::host(workspace, ".").unwrap()),
    )
    .request_policy(AgentRequestPolicy::new(
        GenerationLimits::new(Some(output), Vec::new()).unwrap(),
        ReasoningPolicy::Disabled,
    ))
    .build()
    .map_err(|error| error.to_string())?;
    let result = agent
        .prompt("hello local model")
        .await
        .map_err(|error| error.to_string())?
        .result()
        .await
        .map_err(|error| error.to_string())?;
    agent.shutdown().await.map_err(|error| error.to_string())?;
    match result.outcome() {
        TurnResultOutcome::Completed(response) => Ok(response
            .output()
            .iter()
            .flat_map(plakous::model::ConversationItem::blocks)
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text().to_owned()),
                _ => None,
            })
            .collect()),
        other => Err(format!("{other:?}")),
    }
}

#[test]
fn an_unconfigured_gateway_does_not_list_or_relay_openai_compat() {
    let (dir, paths) = home();
    let gateway = GatewayFixture::start(&paths, &dir.path().join("state"));
    assert!(
        !listed(&gateway.address())
            .iter()
            .any(|name| name == ACCOUNT)
    );
    assert!(
        !status(&gateway.address())
            .iter()
            .any(|row| row.facts.account.as_str() == ACCOUNT)
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let refused = runtime.block_on(connect_gateway(
        &custody(&gateway.address()),
        Arc::new(SystemClock),
        Endpoint::parse("http://127.0.0.1:8080/v1").unwrap(),
        ACCOUNT,
    ));
    assert!(matches!(refused, Err(BuildError::Credential)));
}

#[test]
fn a_configured_endpoint_is_ready_and_relays_with_or_without_its_key() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (dir, paths) = home();
    let gateway = GatewayFixture::start_configured(
        &paths,
        &dir.path().join("state"),
        Composition::default(),
        &format!("[openai_compat]\nbase_url = \"{base}\"\n"),
    );
    let address = gateway.address();
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();

    // Listed and ready before any key is stored: the key is optional.
    assert!(listed(&address).iter().any(|name| name == ACCOUNT));
    let row = |rows: Vec<AccountStatusRow>| {
        rows.into_iter()
            .find(|row| row.facts.account.as_str() == ACCOUNT)
            .expect("openai-compat status row")
    };
    let keyless = row(status(&address));
    assert_eq!(keyless.facts.credential.status, CredentialStatus::Ready);
    assert_eq!(
        keyless.facts.key.as_ref().map(|key| key.source),
        Some(KeySource::Missing)
    );

    let endpoint = Endpoint::parse(&base).unwrap();
    let connect = |endpoint: Endpoint| {
        runtime.block_on(connect_gateway(
            &custody(&address),
            Arc::new(SystemClock),
            endpoint,
            ACCOUNT,
        ))
    };
    // Another endpoint than the gateway's pin is refused before any request.
    assert!(matches!(
        connect(Endpoint::parse("http://192.168.50.3:8080/v1").unwrap()),
        Err(BuildError::Credential)
    ));

    // No key: the relay reaches the server without a credential header.
    let client = connect(endpoint.clone()).unwrap();
    let (head, text) =
        runtime.block_on(async { tokio::join!(serve_one(&listener), turn(&client, &workspace)) });
    assert_eq!(text.unwrap(), "local answer");
    assert!(
        head.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(
        !head.to_ascii_lowercase().contains("authorization"),
        "{head}"
    );

    // `key set openai-compat` stores the bearer the gateway then injects.
    let stored: AdminResponse = client::admin(
        &address,
        None,
        &AdminRequest::KeySet {
            account: account(),
            secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                "synthetic-local-key".to_owned(),
            ))
            .unwrap(),
        },
    )
    .unwrap();
    assert!(
        matches!(stored, AdminResponse::Changed { .. }),
        "{stored:?}"
    );
    let keyed = row(status(&address));
    assert_eq!(keyed.facts.credential.status, CredentialStatus::Ready);
    assert_eq!(
        keyed.facts.key.as_ref().map(|key| key.source),
        Some(KeySource::File)
    );
    // The route prepared without the key is not sent under it.
    assert!(runtime.block_on(turn(&client, &workspace)).is_err());
    let client = connect(endpoint).unwrap();
    let (head, text) =
        runtime.block_on(async { tokio::join!(serve_one(&listener), turn(&client, &workspace)) });
    assert_eq!(text.unwrap(), "local answer");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer synthetic-local-key\r\n"),
        "the bearer header was not injected"
    );
    assert!(!head.contains("plak-custodied"));
}
