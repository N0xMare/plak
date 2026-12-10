//! `list_dir` on a runner's workspace keeps the host listing's contract
//! where the backend's walk allows: a regular file is refused, and a
//! listing cut short says so.

use super::*;
use plakous_tools::RunnerId;
use plakous_tools::internal::runner::{
    RunnerBackend, RunnerCall, RunnerCallFuture, RunnerFailure, RunnerLink, RunnerVerbFamily,
    ServeFailure, runner_descriptor, runner_environment_validated, serve,
};
use serde_json::json;

/// The runner side in process: environment calls only.
struct Loopback(ExecutionEnvironment);

impl RunnerLink for Loopback {
    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        if call.verb().family() != RunnerVerbFamily::Environment {
            return Box::pin(std::future::ready(Err(RunnerFailure::Unsupported)));
        }
        let served = serve(
            &self.0,
            call.verb().as_str(),
            call.payload().clone(),
            plakous_tools::OperationContext::new(call.cancellation().clone()),
        );
        Box::pin(async move {
            served.await.map_err(|failure| match failure {
                ServeFailure::Backend { error, .. } => RunnerFailure::Backend(error),
                ServeFailure::Unsupported => RunnerFailure::Unsupported,
            })
        })
    }
}

fn on_runner(root: &std::path::Path) -> TestResult<Arc<ExecutionEnvironment>> {
    let scope = ExecutionEnvironmentScope::Run(ids(1)?.run);
    let runner_side =
        ExecutionEnvironment::host(scope, root, ".", ExecutionEnvironmentConfig::default())?;
    let descriptor = runner_descriptor(&runner_side, RunnerId::new("loopback")?)?;
    let environment = runner_environment_validated(
        scope,
        runner_side.root(),
        runner_side.cwd(),
        ExecutionEnvironmentConfig::default(),
        Arc::new(RunnerBackend::new(
            descriptor,
            Arc::new(Loopback(runner_side.clone())),
        )?),
    )?;
    assert!(environment.is_remote());
    Ok(Arc::new(environment))
}

async fn list(environment: Arc<ExecutionEnvironment>, path: &str) -> TestResult<ToolOutcome> {
    execute(
        &registry(Arc::new(InMemoryPlanState::new()))?,
        environment,
        ids(1)?,
        "search_repository",
        &json!({"path": path, "query": "", "list_directory": true}).to_string(),
    )
    .await
}

#[tokio::test]
async fn a_runner_listing_refuses_a_regular_file_as_the_host_listing_does() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("dir"))?;
    fs::write(root.path().join("dir/inner.txt"), b"inner\n")?;
    fs::write(root.path().join("file.txt"), b"file\n")?;
    let host = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(ids(1)?.run),
        root.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?);
    for environment in [host, on_runner(root.path())?] {
        let refused = list(Arc::clone(&environment), "file.txt").await?;
        assert_eq!(refused.kind(), ToolOutcomeKind::Failure);
        assert_eq!(text(&refused)?, "list_dir target is not a directory");
        // A directory holding one file still lists it.
        let listed = list(environment, "dir").await?;
        assert_eq!(listed.kind(), ToolOutcomeKind::Success);
        assert!(text(&listed)?.ends_with("inner.txt"));
    }
    Ok(())
}

#[tokio::test]
async fn a_runner_listing_cut_short_ends_with_a_marker() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("small"))?;
    fs::write(root.path().join("small/only.txt"), b"")?;
    fs::create_dir(root.path().join("wide"))?;
    for index in 0..5_000 {
        fs::write(root.path().join(format!("wide/entry-{index:05}.txt")), b"")?;
    }
    let environment = on_runner(root.path())?;
    let whole = list(Arc::clone(&environment), "small").await?;
    assert!(!text(&whole)?.contains("[truncated"));
    let cut = list(environment, "wide").await?;
    assert_eq!(cut.kind(), ToolOutcomeKind::Success);
    let listed = text(&cut)?;
    let marker = listed.lines().last().ok_or("an empty listing")?;
    assert!(
        marker.starts_with("[truncated: the listing stopped after "),
        "no marker ends the cut listing: {marker}"
    );
    let entries = listed
        .lines()
        .filter(|line| line.starts_with("entry-"))
        .count();
    assert!(entries < 5_000, "the listing was not cut: {entries}");
    assert!(marker.contains(&format!("after {entries} entries")));
    Ok(())
}
