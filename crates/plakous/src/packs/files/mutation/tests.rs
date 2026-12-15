use super::*;
use plakous_tools::{WorkspaceMutation, WorkspaceReplacement};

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
