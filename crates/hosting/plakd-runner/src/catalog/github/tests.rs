use std::os::unix::fs::PermissionsExt as _;

use super::*;

/// A `gh` that runs `body` as a shell script and appends its arguments to
/// `asked`.
fn fake(body: &str) -> (tempfile::TempDir, impl Fn() -> Command + use<>) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gh");
    let asked = directory.path().join("asked");
    let script = format!(
        "#!/bin/sh\necho \"$GH_HOST $*\" >> {}\n{body}\n",
        asked.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (directory, move || Command::new(&path))
}

fn entry(name: &str) -> serde_json::Value {
    serde_json::json!({
        "full_name": name,
        "private": true,
        "clone_url": format!("https://github.com/{name}.git"),
        "ssh_url": format!("git@github.com:{name}.git"),
    })
}

#[test]
fn a_login_lists_its_repositories_without_being_asked_for_a_token() {
    let mut hostile = entry("N0xMare/other");
    hostile["clone_url"] = "ext::sh -c touch".into();
    let mut disguised = entry("N0xMare/safe");
    disguised["clone_url"] = "https://evil.example/N0xMare/safe.git".into();
    let page = serde_json::json!([entry("N0xMare/plak"), hostile, disguised]);
    let (directory, gh) = fake(&format!("echo '{page}'"));
    assert_eq!(
        list(gh),
        GithubListing::Listed {
            repositories: vec![GithubRepository {
                name: "N0xMare/plak".into(),
                https: Repository::parse("https://github.com/N0xMare/plak.git").unwrap(),
                ssh: Repository::parse("git@github.com:N0xMare/plak.git").unwrap(),
                private: true,
            }],
            truncated: false,
        }
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("asked")).unwrap(),
        "github.com api user/repos?sort=pushed&per_page=100&page=1 \
         --jq map({full_name, private, clone_url, ssh_url})\n"
    );
}

#[test]
fn a_long_list_is_cut_and_says_so() {
    let page = serde_json::Value::Array((0..PAGE).map(|at| entry(&format!("o/r{at}"))).collect());
    let (directory, gh) = fake(&format!("echo '{page}'"));
    let GithubListing::Listed {
        repositories,
        truncated,
    } = list(gh)
    else {
        panic!("not listed");
    };
    assert_eq!((repositories.len(), truncated), (MAX_REPOSITORIES, true));
    let asked = std::fs::read_to_string(directory.path().join("asked")).unwrap();
    assert_eq!(asked.lines().count(), 4);
}

/// The pages of a login with exactly as many repositories as are listed.
#[test]
fn a_list_that_ends_at_the_limit_is_not_cut() {
    let page = serde_json::Value::Array((0..PAGE).map(|at| entry(&format!("o/r{at}"))).collect());
    let (_directory, gh) = fake(&format!(
        "case \"$*\" in *page=4*) echo '[]';; *) echo '{page}';; esac"
    ));
    assert!(matches!(
        list(gh),
        GithubListing::Listed { repositories, truncated: false }
            if repositories.len() == MAX_REPOSITORIES
    ));
}

#[test]
fn a_machine_without_a_usable_login_says_which_and_repeats_nothing() {
    assert_eq!(
        list(|| Command::new("/nonexistent/gh")),
        GithubListing::NotInstalled
    );
    for (body, expected) in [
        (
            "echo 'gh auth login' >&2; exit 4",
            GithubListing::NotLoggedIn,
        ),
        (
            "echo 'gh: Bad credentials (HTTP 401)' >&2; exit 1",
            GithubListing::NotLoggedIn,
        ),
        ("echo 'no network' >&2; exit 1", GithubListing::Failed),
        ("echo 'not json'", GithubListing::Failed),
    ] {
        let (_directory, gh) = fake(body);
        assert_eq!(list(gh), expected, "{body}");
    }
}
