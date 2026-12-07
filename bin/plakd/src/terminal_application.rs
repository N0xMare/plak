//! Plak terminal input and browser launch adapters.

pub use plakd_gateway::secret_line::read_terminal_secret_line;

/// Requests opening one provider authorization URL with the host's browser.
///
/// The URL is passed as one literal argument without a shell. A `true` result
/// means the opener process was spawned, not that authorization completed.
#[must_use]
#[cfg(any(unix, windows))]
pub fn request_browser_open(url: &str) -> bool {
    let mut command = browser_command(url);
    let Ok(mut child) = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let _reaper = std::thread::spawn(move || {
        let _status = child.wait();
    });
    true
}

/// Reports that no supported browser opener exists on this host target.
#[must_use]
#[cfg(not(any(unix, windows)))]
pub fn request_browser_open(_url: &str) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn browser_command(url: &str) -> std::process::Command {
    let mut command = std::process::Command::new("open");
    command.arg(url);
    command
}

#[cfg(all(unix, not(target_os = "macos")))]
fn browser_command(url: &str) -> std::process::Command {
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url);
    command
}

#[cfg(windows)]
fn browser_command(url: &str) -> std::process::Command {
    let mut command = std::process::Command::new("rundll32");
    command.arg("url.dll,FileProtocolHandler").arg(url);
    command
}

#[cfg(test)]
mod tests;
