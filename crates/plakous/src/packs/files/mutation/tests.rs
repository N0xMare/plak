use super::*;
use plakous_tools::{WorkspaceMutation, WorkspaceReplacement};

#[tokio::test]
async fn prewrite_io_error_proves_no_effect() -> Result<(), Box<dyn std::error::Error>> {
    use plakous_tools::{
        ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
        OperationContext,
    };

    let workspace = tempfile::tempdir()?;
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000401".parse()?),
        workspace.path(),
        workspace.path(),
        ExecutionEnvironmentConfig::default(),
    )?;
    let name = "x".repeat(512);
    let path = Path::new(&name);
    let error = environment
        .read_workspace(
            WorkspaceReadSliceRequest::start(path, 8192)?,
            OperationContext::new(plakous_model::CancellationToken::new()),
        )
        .await
        .err()
        .ok_or("opened an overlong name")?;
    assert_eq!(error.kind(), ExecutionBackendErrorKind::Io);
    // Unlike path lookup, the subsequent open and read do not certify no effect.
    let mapped = write_read_error(path, error.with_proven_no_effect(false));
    assert_eq!(mapped.kind(), ToolRuntimeErrorKind::Execution);
    assert!(mapped.proven_no_effect());
    Ok(())
}

#[test]
fn oversized_named_result_is_refused_before_mutation() -> Result<(), Box<dyn std::error::Error>> {
    let mutations = (0..256)
        .map(|index| {
            WorkspaceMutation::new(
                format!("{index:03}-{}", "\n".repeat(200)),
                WorkspaceExpectedFileState::Missing,
                WorkspaceReplacement::content(Vec::new()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let transaction = WorkspaceMutationTransaction::new(mutations)?;
    assert!(preflight_result(&transaction).is_err());
    Ok(())
}
