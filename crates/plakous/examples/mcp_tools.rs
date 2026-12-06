//! Freeze a tool from a caller-selected stdio MCP server and register its pack.
//!
//! ```sh
//! cargo run -p plakous --example mcp_tools --features mcp -- \
//!     tool_name /path/to/mcp-server [server-args...]
//! ```
//!
//! With no arguments this prints usage without starting a process. It does not
//! invoke a tool or contact a model provider.

use std::sync::Arc;
use std::time::Duration;

use plakous::mcp::{McpClient, McpStdioServer, McpToolPack, McpToolSelection};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, McpServerName,
    ToolPack, ToolRegistryBuilder,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let (Some(tool), Some(program)) = (arguments.next(), arguments.next()) else {
        println!("usage: mcp_tools TOOL /path/to/mcp-server [server-args...]");
        return Ok(());
    };
    let directory = tempfile::tempdir()?;
    let root = std::fs::canonicalize(directory.path())?;
    let environment = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse()?),
        root,
        ".",
        ExecutionEnvironmentConfig::default(),
    )?);
    let client = Arc::new(
        McpClient::spawn_stdio(
            McpServerName::new("example")?,
            McpStdioServer::new(program, arguments),
            &environment,
            Duration::from_secs(30),
        )
        .await?,
    );
    let registered = async {
        let listing = client
            .freeze(None, &McpToolSelection::Named(vec![tool]))
            .await?;
        let pack = McpToolPack::new(Arc::clone(&client), listing.records().to_vec())?;
        let mut registry = ToolRegistryBuilder::default();
        for registration in pack.registrations()? {
            registry.register(registration)?;
        }
        // Pass the frozen registry to AgentBuilder and use its definitions
        // when configuring a model, as in direct_custom_tool.
        for definition in registry.freeze().definitions() {
            println!("registered {}", definition.name());
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    client.close().await;
    registered
}
