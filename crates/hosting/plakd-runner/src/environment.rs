//! The process environment a runner machine reads: the account's own
//! `PATH`, `HOME`, `USER` and `SHELL`, its state home, its service manager,
//! and the operator's uplink channel cap. Nothing here is session authority.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// This process's `PATH`, when set and valid text.
pub fn inherited_path() -> Option<String> {
    std::env::var_os("PATH").and_then(|value| value.into_string().ok())
}

/// This process's `HOME`, when set and valid text.
pub fn inherited_home() -> Option<String> {
    std::env::var_os("HOME").and_then(|value| value.into_string().ok())
}

/// Runner-local account name, used only if passwd lookup is unavailable.
pub fn inherited_user() -> Option<String> {
    std::env::var_os("USER").and_then(|value| value.into_string().ok())
}

/// The user's login shell, when `SHELL` names an absolute path.
pub fn login_shell() -> Option<String> {
    std::env::var_os("SHELL")
        .and_then(|value| value.into_string().ok())
        .filter(|shell| shell.starts_with('/'))
}

/// The operator's login home: the user skills root (`~/.agents/skills`);
/// never a product-state default.
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Whether a service manager started this process.
pub(crate) fn service_managed() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// The operator's hosted channel cap for `runner connect --edge`, unparsed.
pub(crate) fn runner_edge_channels() -> Option<OsString> {
    std::env::var_os("PLAK_RUNNER_EDGE_CHANNELS")
}

/// Only the transport variables needed to reach the caller's user manager.
#[cfg(not(target_os = "macos"))]
pub(crate) fn user_manager_environment() -> Vec<(&'static str, OsString)> {
    [
        ("XDG_RUNTIME_DIR", std::env::var_os("XDG_RUNTIME_DIR")),
        (
            "DBUS_SESSION_BUS_ADDRESS",
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS"),
        ),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| (name, value)))
    .collect()
}

/// The product home: `$PLAK_HOME` when set, else `$HOME/.plak`.
pub fn product_home() -> Result<PathBuf, String> {
    resolve_product_home(
        std::env::var_os("PLAK_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// The product home `plak_home` and `home` name, both absolute.
pub fn resolve_product_home(
    plak_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = plak_home.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(explicit);
        if !path.is_absolute() {
            return Err("PLAK_HOME must be an absolute path".to_owned());
        }
        return Ok(path);
    }
    let home = home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is unavailable".to_owned())?;
    if !home.is_absolute() {
        return Err("HOME must be an absolute path".to_owned());
    }
    Ok(home.join(".plak"))
}

/// `$XDG_STATE_HOME`, or `$HOME/.local/state`; never relative.
pub fn application_state_home() -> Result<PathBuf, String> {
    resolve_xdg_state_home(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub(crate) fn resolve_xdg_state_home(
    explicit: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(explicit);
        if path.is_absolute() {
            return Ok(path);
        }
        return Err("XDG_STATE_HOME must be absolute".to_owned());
    }
    let home = home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "XDG_STATE_HOME is unset and HOME is unavailable".to_owned())?;
    if !home.is_absolute() {
        return Err("HOME must be absolute".to_owned());
    }
    Ok(home.join(".local/state"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_xdg_state_home_matrix_rejects_relative_roots_and_handles_empty_values() {
        assert_eq!(
            resolve_xdg_state_home(Some(OsStr::new("/state")), None).unwrap(),
            PathBuf::from("/state")
        );
        assert_eq!(
            resolve_xdg_state_home(None, Some(OsStr::new("/home/user"))).unwrap(),
            PathBuf::from("/home/user/.local/state")
        );
        assert_eq!(
            resolve_xdg_state_home(Some(OsStr::new("")), Some(OsStr::new("/home/user"))).unwrap(),
            PathBuf::from("/home/user/.local/state")
        );
        assert!(resolve_xdg_state_home(Some(OsStr::new("relative-state")), None).is_err());
        assert!(resolve_xdg_state_home(None, Some(OsStr::new("relative-home"))).is_err());
        assert!(
            resolve_xdg_state_home(Some(OsStr::new("")), Some(OsStr::new("relative-home")))
                .is_err()
        );
        assert!(resolve_xdg_state_home(Some(OsStr::new("")), Some(OsStr::new(""))).is_err());
        assert!(resolve_xdg_state_home(None, None).is_err());
    }

    #[test]
    fn product_home_is_an_absolute_plak_home_or_below_home() {
        assert_eq!(
            resolve_product_home(Some(OsStr::new("/srv/plak")), Some(OsStr::new("/home/u")))
                .unwrap(),
            PathBuf::from("/srv/plak")
        );
        assert_eq!(
            resolve_product_home(Some(OsStr::new("")), Some(OsStr::new("/home/u"))).unwrap(),
            PathBuf::from("/home/u/.plak")
        );
        assert!(resolve_product_home(Some(OsStr::new("rel")), None).is_err());
        assert!(resolve_product_home(None, Some(OsStr::new("rel"))).is_err());
        assert!(resolve_product_home(None, None).is_err());
    }
}
