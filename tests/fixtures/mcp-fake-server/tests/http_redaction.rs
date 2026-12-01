//! Isolated tracing subscriber for the MCP HTTP credential redaction check.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use plakous::mcp::{McpPool, McpToolPack, McpToolSelection};
use plakous_mcp_fake_server::http::serve_http;
use plakous_mcp_fake_server::{FakeServer, Style};
use plakous_tools::{ToolPack, ToolRegistryBuilder, register_packs};

mod common;
#[path = "common/http.rs"]
mod http_fixture;

use common::{TestResult, execute, workspace};
use http_fixture::{API_KEY, TOKEN, gate, spec};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn secrets_reach_the_server_but_never_logs_outcomes_or_debug() -> TestResult {
    let capture = Capture::default();
    let writer = capture.clone();
    // This binary has one test, so the global subscriber sees client
    // events without racing thread-local subscribers or capturing the peer.
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "off,plakous_mcp=trace,plakous_providers::transport=trace",
        ))
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    let server = FakeServer::new(Style::Initialize, Arc::new(|| {}));
    let fixture = serve_http(server, gate()).await?;
    let workspace = workspace()?;
    let pool = McpPool::new();
    let spec = spec(&fixture, Arc::new(Mutex::new(TOKEN)))?;
    let spec_debug = format!("{spec:?}");
    let lease = pool.lease(spec, Arc::clone(&workspace.environment)).await?;
    let listing = lease.freeze(&McpToolSelection::All).await?;
    let mut shown = vec![spec_debug, format!("{lease:?}"), format!("{listing:?}")];
    let pack: Arc<dyn ToolPack> = Arc::new(McpToolPack::new(lease, &listing));
    let mut builder = ToolRegistryBuilder::default();
    register_packs(&[pack], &mut builder)?;
    let registry = builder.freeze();
    for (tool, arguments) in [("echo", r#"{"text":"hi"}"#), ("fail", "{}")] {
        let outcome = execute(
            &registry,
            Arc::clone(&workspace.environment),
            &format!("mcp__remote__{tool}"),
            arguments,
        )
        .await?;
        shown.push(format!("{outcome:?}"));
        shown.push(outcome.joined_text());
    }
    fixture.revoke_credentials();
    let refused = execute(
        &registry,
        Arc::clone(&workspace.environment),
        "mcp__remote__echo",
        "{\"text\":\"x\"}",
    )
    .await?;
    shown.push(refused.joined_text());
    pool.shutdown().await;

    let requests = fixture.observed().requests();
    let authorized = requests
        .iter()
        .find(|request| request.refused.is_none())
        .ok_or("no request")?;
    assert_eq!(
        authorized.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(authorized.header("x-api-key"), Some(API_KEY));

    let logs = String::from_utf8(
        capture
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    )?;
    assert!(logs.contains("mcp HTTP request dispatch"), "{logs}");
    shown.push(logs);
    for text in shown {
        assert!(!text.contains(TOKEN) && !text.contains(API_KEY), "{text}");
    }
    Ok(())
}
