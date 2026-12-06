//! The Streamable HTTP client against the scripted rmcp server on a loopback
//! port, through the native transport and the registered pack's executor.

use std::sync::Arc;
use std::time::Duration;

use plakous::mcp::{McpClient, McpErrorKind, McpHttpEndpoint, McpToolPack, McpToolSelection};
use plakous::runtime::http::NativeHttpTransport;
use plakous_mcp_fake_server::http::{HttpFixture, HttpGate, serve_http};
use plakous_mcp_fake_server::{FakeServer, Style};
use plakous_tools::{
    McpServerName, ToolOutcomeKind, ToolPack, ToolRegistryBuilder, register_packs,
};

mod common;

use common::{TestResult, execute, workspace};

const TOKEN: &str = "tok-7f3a9c";
const API_KEY: &str = "key-51d0e2";

async fn fixture() -> TestResult<(HttpFixture, Arc<plakous_mcp_fake_server::Observed>)> {
    let server = FakeServer::new(Style::Initialize, Arc::new(|| {}));
    let observed = server.observed();
    let gate = HttpGate {
        bearer: Some(TOKEN.to_owned()),
        header: Some(("x-api-key".to_owned(), API_KEY.to_owned())),
    };
    Ok((serve_http(server, gate).await?, observed))
}

async fn connect(
    fixture: &HttpFixture,
    token: &str,
) -> TestResult<Result<McpClient, plakous::mcp::McpError>> {
    let endpoint = McpHttpEndpoint::new(&fixture.url())?
        .with_bearer(token)?
        .with_secret_header("X-Api-Key", API_KEY)?
        .with_header("X-Lebop-Workspace", "ws-1")?;
    let transport = NativeHttpTransport::new(Duration::from_secs(20))?;
    Ok(McpClient::connect_http(
        McpServerName::new("remote")?,
        endpoint,
        Arc::new(transport),
        Duration::from_secs(20),
    )
    .await)
}

#[tokio::test]
async fn calls_run_over_streamable_http_with_the_session_and_end_with_delete() -> TestResult {
    let (fixture, calls) = fixture().await?;
    let client = Arc::new(connect(&fixture, TOKEN).await??);
    let listing = client.freeze(None, &McpToolSelection::All).await?;
    assert_eq!(listing.records().len(), 12);
    let pack: Arc<dyn ToolPack> = Arc::new(McpToolPack::new(
        Arc::clone(&client),
        listing.records().to_vec(),
    )?);
    let mut builder = ToolRegistryBuilder::default();
    register_packs(&[pack], &mut builder)?;
    let registry = builder.freeze();
    let workspace = workspace()?;
    let environment = &workspace.environment;

    let echo = execute(
        &registry,
        Arc::clone(environment),
        "mcp__remote__echo",
        r#"{"text":"hi"}"#,
    )
    .await?;
    assert_eq!(echo.kind(), ToolOutcomeKind::Success, "{echo:?}");
    assert!(echo.joined_text().ends_with("\nhi"));
    let refused = execute(
        &registry,
        Arc::clone(environment),
        "mcp__remote__rpc_error",
        "{}",
    )
    .await?;
    assert_eq!(refused.kind(), ToolOutcomeKind::Failure, "{refused:?}");
    assert!(
        refused.joined_text().contains("scripted RPC refusal"),
        "{refused:?}"
    );
    let failed = execute(
        &registry,
        Arc::clone(environment),
        "mcp__remote__fail",
        "{}",
    )
    .await?;
    assert_eq!(failed.kind(), ToolOutcomeKind::Failure);
    assert_eq!(calls.calls(), ["echo", "rpc_error", "fail"]);
    client.close().await;

    let seen = fixture.observed().requests();
    let session = seen
        .iter()
        .find_map(|request| request.issued_session.clone())
        .ok_or("no session issued")?;
    assert!(seen.iter().all(|request| request.method != "GET"));
    for request in &seen[1..] {
        assert_eq!(request.header("mcp-session-id"), Some(session.as_str()));
        assert_eq!(request.header("x-lebop-workspace"), Some("ws-1"));
    }
    assert_eq!(
        seen.last().map(|request| request.method.as_str()),
        Some("DELETE")
    );
    Ok(())
}

#[tokio::test]
async fn refused_and_expired_credentials_fail_typed() -> TestResult {
    let (fixture, _) = fixture().await?;
    let error = connect(&fixture, "wrong").await?.err().ok_or("connected")?;
    assert_eq!(error.kind(), McpErrorKind::Authorization);
    assert!(!format!("{error:?}").contains("wrong"));

    let client = connect(&fixture, TOKEN).await??;
    fixture.expire_next_session_post();
    let error = client.ping().await.err().ok_or("pinged")?;
    assert_eq!(error.kind(), McpErrorKind::Closed);
    fixture.revoke_credentials();
    let error = client.ping().await.err().ok_or("pinged")?;
    assert_eq!(error.kind(), McpErrorKind::Authorization);
    Ok(())
}
