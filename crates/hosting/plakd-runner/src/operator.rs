//! Runner-owned admission and curated shell context for operator terminals.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous::runner::operator::{OperatorAccountFallback, OperatorLaunch, OperatorWorkspace};
use plakous::runner::protocol::operator::OperatorRefusal;

use crate::{Failure, Result, home};

/// The operator-terminal workspace policy for the product home `product`:
/// an existing canonical directory outside the product home and the XDG
/// state, and under `roots` when the runner lists them.
pub fn workspace(product: &Path, roots: Option<Vec<PathBuf>>) -> Result<Arc<OperatorWorkspace>> {
    let excluded = product.to_path_buf();
    let state = plakd_accounts::application_state_home()
        .map_err(Failure::new)?
        .join(plakd_accounts::APPLICATION);
    let path = crate::environment::inherited_path()
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    let fallback = crate::environment::login_shell()
        .zip(crate::environment::inherited_home())
        .zip(crate::environment::inherited_user())
        .map(|((shell, home), user)| OperatorAccountFallback {
            shell: shell.into(),
            home: home.into(),
            user,
        });
    Ok(Arc::new(move |candidate: &Path| {
        let canonical = candidate
            .canonicalize()
            .map_err(|_| OperatorRefusal::WorkspaceUnavailable)?;
        if canonical != candidate
            || !canonical.is_dir()
            || home::overlaps_home(&canonical, &excluded)
            || home::overlaps_home(&canonical, &state)
            || roots
                .as_ref()
                .is_some_and(|roots| !home::admitted_workspace(roots, &excluded, &canonical))
        {
            return Err(OperatorRefusal::WorkspaceUnavailable);
        }
        operator_launch(&canonical, path.clone(), fallback.clone())
    }))
}

/// Constructs the runner-account operator shell context with the same existing
/// copy shim and discovery ceiling as agent processes, but no delegated env.
///
/// # Errors
/// Account, executable shell, or required copy shim is unavailable.
pub fn operator_launch(
    workspace: &Path,
    path: String,
    fallback: Option<OperatorAccountFallback>,
) -> std::result::Result<OperatorLaunch, OperatorRefusal> {
    let mut launch =
        plakous::runner::operator::account_launch(workspace.to_path_buf(), path, fallback)?;
    let prefix = workspace.join(".plak/bin");
    let known_copy = crate::workspace::git_redirect_fence::is_minted_occupancy_copy(workspace);
    let shim_present = prefix.join("git").is_file() || prefix.join("jj").is_file();
    if known_copy && !shim_present {
        return Err(OperatorRefusal::WorkspaceUnavailable);
    }
    if known_copy || shim_present {
        let canonical = prefix
            .canonicalize()
            .map_err(|_| OperatorRefusal::WorkspaceUnavailable)?;
        if !canonical.starts_with(workspace) || canonical.to_str().is_none_or(|s| s.contains(':')) {
            return Err(OperatorRefusal::WorkspaceUnavailable);
        }
        launch.path = format!("{}:{}", canonical.display(), launch.path);
    }
    if crate::workspace::git_redirect_fence::is_minted_jj_copy(workspace) {
        launch.discovery_ceiling = workspace.parent().map(Path::to_path_buf);
    }
    Ok(launch)
}
