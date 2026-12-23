//! The process environment a runner machine reads: the account's own
//! `PATH`, `HOME`, `USER` and `SHELL`, its service manager, and the
//! operator's uplink channel cap. The product and state homes resolve in
//! `plakd-accounts`. Nothing here is session authority.

use std::ffi::OsString;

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

/// Whether a service manager started this process.
pub(crate) fn service_managed() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// The operator's hosted channel cap for `runner connect --edge`, unparsed.
pub(crate) fn runner_edge_channels() -> Option<OsString> {
    std::env::var_os("PLAK_RUNNER_EDGE_CHANNELS")
}

/// Optional explicit Tokio worker-thread override (`TOKIO_WORKER_THREADS`), unparsed.
#[must_use]
pub fn tokio_worker_threads() -> Option<OsString> {
    std::env::var_os("TOKIO_WORKER_THREADS")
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
