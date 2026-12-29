//! The GitHub repositories of the machine's own `gh` login (spec 01 §8.4).
//! `gh` is asked for four fields of each and never for its token, and none
//! of its error text leaves the machine.

use std::process::Command;
use std::time::Duration;

use plakd_wire_types::projects::{GithubListing, GithubRepository, MAX_REPOSITORIES, Repository};
use serde::Deserialize;

use crate::workspace::occupancy_vcs::capture_output;

/// How long `gh` may take for one page.
const PAGE_TIMEOUT: Duration = Duration::from_secs(10);
const PAGE: usize = 100;
/// The most one page may print.
const OUTPUT_LIMIT: usize = 1024 * 1024;
/// `gh`'s exit code for a command that needs a login.
const LOGIN_NEEDED: i32 = 4;

#[derive(Deserialize)]
struct Listed {
    full_name: String,
    private: bool,
    clone_url: String,
    ssh_url: String,
}

/// Lists what the login owns, collaborates on or reaches through an
/// organization, most recently pushed first.
pub(super) fn repositories() -> GithubListing {
    list(|| Command::new("gh"))
}

fn list(gh: impl Fn() -> Command) -> GithubListing {
    let mut repositories = Vec::new();
    let mut truncated = true;
    // One page past the limit tells a list that ends there from a longer one.
    for page in 1..=MAX_REPOSITORIES.div_ceil(PAGE) + 1 {
        let mut command = gh();
        command
            .current_dir("/")
            .env("GH_HOST", "github.com")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env_remove("GH_DEBUG")
            .env_remove("GH_FORCE_TTY")
            .arg("api")
            .arg(format!(
                "user/repos?sort=pushed&per_page={PAGE}&page={page}"
            ))
            .args(["--jq", "map({full_name, private, clone_url, ssh_url})"]);
        let output = match capture_output(command, PAGE_TIMEOUT, None, OUTPUT_LIMIT) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return GithubListing::NotInstalled;
            }
            Err(_) => return GithubListing::Failed,
        };
        if !output.status.success() {
            // A login GitHub no longer accepts needs the same remedy.
            let refused = String::from_utf8_lossy(&output.stderr).contains("(HTTP 401)");
            return if refused || output.status.code() == Some(LOGIN_NEEDED) {
                GithubListing::NotLoggedIn
            } else {
                GithubListing::Failed
            };
        }
        let Ok(listed) = serde_json::from_slice::<Vec<Listed>>(&output.stdout) else {
            return GithubListing::Failed;
        };
        let last = listed.len() < PAGE;
        repositories.extend(listed.into_iter().filter_map(admitted));
        if last {
            truncated = repositories.len() > MAX_REPOSITORIES;
            break;
        }
    }
    repositories.truncate(MAX_REPOSITORIES);
    GithubListing::Listed {
        repositories,
        truncated,
    }
}

/// The repository, when both its addresses are ones Plak passes to `git` and
/// name what `full_name` says.
fn admitted(listed: Listed) -> Option<GithubRepository> {
    let https = Repository::parse(&listed.clone_url).ok()?;
    let ssh = Repository::parse(&listed.ssh_url).ok()?;
    let key = format!("github.com/{}", listed.full_name.to_ascii_lowercase());
    (https.key() == key && ssh.key() == key).then_some(GithubRepository {
        name: listed.full_name,
        https,
        ssh,
        private: listed.private,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a scripted gh")]
mod tests;
