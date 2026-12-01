use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::bind_node_tool_plan_async;
use crate::hosted::agent::{ProductStateRoots, roots::doubles};
use crate::hosted::mcp_binding::McpBinding;
use crate::hosted::tool_plan::{NodeToolSelection, TemplateToolSelection, ToolRoute};

#[test]
fn slow_mcp_startup_during_node_binding_leaves_the_async_worker_free() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let entered = root.join("entered");
    let release = root.join("release");
    let server = std::env::var("PLAK_MCP_SERVER").expect("MCP server fixture");
    let script = r#": > "$1"; n=0
        while [ ! -f "$2" ] && [ $((n += 1)) -le 750 ]; do sleep 0.02; done
        [ -f "$2" ] && exec "$3"
        exit 1"#;
    let tools = NodeToolSelection {
        selection: TemplateToolSelection::parse(["mcp:fake/echo"]).unwrap(),
        tool_sections: [(
            "mcp_servers.fake".to_owned(),
            format!(
                "[mcp_servers.fake]\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\n\
                 args = [\"-c\", {script:?}, \"mcp-startup\", {:?}, {:?}, {server:?}]\n\
                 startup_seconds = 20\ncall_seconds = 120\n",
                entered.to_str().unwrap(),
                release.to_str().unwrap(),
            ),
        )]
        .into(),
        mcp_tools: None,
    };
    let roots = ProductStateRoots::new(
        root.to_owned(),
        root.join("runtime.sqlite3"),
        root.join("state"),
        Arc::new(doubles::NoTelemetry),
        Arc::new(doubles::MemoryTreeStoreFactory),
        Arc::new(doubles::UnpinnedRosterSource),
        Arc::new(doubles::NoSidecars),
        Arc::new(doubles::NoOpenRouterCredential),
        Arc::new(crate::hosted::platform::UnavailableCredentials),
        Arc::new(crate::hosted::session_store::MemoryStore::new()),
    )
    .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let root = root.to_owned();
    let binding = runtime.spawn(async move {
        bind_node_tool_plan_async(
            &tools,
            Some(ToolRoute::OpenAi),
            "openai",
            &root,
            &roots,
            McpBinding::Lease,
        )
        .await
    });
    let timeout = Duration::from_secs(5);
    let deadline = Instant::now() + timeout;
    while !entered.exists() && !binding.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let held = entered.exists() && !binding.is_finished();
    let (ran, ran_on_worker) = mpsc::channel();
    runtime.spawn(async move {
        let _ = ran.send(());
    });
    let progress = ran_on_worker.recv_timeout(timeout);
    std::fs::write(release, []).unwrap();
    let result = runtime.block_on(binding).unwrap();
    assert!(held, "the MCP server was not waiting at startup");
    assert!(
        progress.is_ok(),
        "the pending MCP startup occupied the async worker"
    );
    assert!(result.is_ok(), "MCP binding failed: {:?}", result.err());
}
