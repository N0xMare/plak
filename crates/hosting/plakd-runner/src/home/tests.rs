use std::sync::{Arc, Barrier};

use super::*;

const RACE_HOME: &str = "PLAK_TEST_HOST_ID_RACE_HOME";
const RACE_CHILD: &str = "home::tests::host_id_race_child";

#[test]
fn runner_state_identity_stays_in_the_open_directory() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("runner");
    let moved = root.path().join("moved");
    let directory = private_directory(&home, &home).unwrap();
    std::fs::rename(&home, &moved).unwrap();
    std::os::unix::fs::symlink(root.path(), &home).unwrap();
    stage_and_link(&directory, "runner-id", b"id").unwrap();
    assert!(!root.path().join("runner-id").exists());
    assert_eq!(std::fs::read(moved.join("runner-id")).unwrap(), b"id");
    assert_eq!(moved.read_dir().unwrap().count(), 1);
}

/// The second process of the race: waits for the go file, then makes or
/// reads the home's host id and prints it.
#[test]
#[ignore = "process child entrypoint used only by the host-id race"]
fn host_id_race_child() {
    let Some(home) = std::env::var_os(RACE_HOME).map(PathBuf::from) else {
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !home.join("go").exists() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let id = host_id(&home).unwrap();
    println!("host-id={id}");
}

/// First uses racing on a fresh home, in threads and in a second process,
/// all succeed and all return the one id the file holds, leaving no staged
/// file behind.
#[test]
fn racing_first_uses_agree_on_one_host_id() {
    const THREADS: usize = 16;
    for _ in 0..20 {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                RACE_CHILD,
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RACE_HOME, &home)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let start = Arc::new(Barrier::new(THREADS + 1));
        let racers: Vec<_> = (0..THREADS)
            .map(|_| {
                let (start, home) = (Arc::clone(&start), home.clone());
                std::thread::spawn(move || {
                    start.wait();
                    host_id(&home)
                })
            })
            .collect();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("go"), "").unwrap();
        start.wait();
        let mut ids: Vec<String> = racers
            .into_iter()
            .map(|racer| racer.join().unwrap().expect("no first use is refused"))
            .collect();
        let output = child.wait_with_output().unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        let complaint = format!("{printed}{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "{complaint}");
        ids.push(
            printed
                .split("host-id=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or_else(|| panic!("the second process printed no id: {complaint}"))
                .to_owned(),
        );
        let file = std::fs::read_to_string(home.join("host-id")).unwrap();
        assert!(ids.iter().all(|id| *id == file.trim()), "{ids:?} != {file}");
        let staged: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(".host-id"))
            .collect();
        assert!(staged.is_empty(), "{staged:?}");
    }
}

/// A directory another user owns is never taken for a private one, even
/// where its mode could not be changed anyway.
#[test]
fn another_users_directory_is_never_private() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let path = Path::new("/usr");
    let refused = private_directory(path, path).unwrap_err();
    assert!(
        refused.to_string().contains("belongs to another user"),
        "{refused}"
    );
}

#[test]
fn runner_state_config_defaults_only_when_missing() {
    let root = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(root.path(), &VersionTriple::current("test", "debug"));
    assert_eq!(home.config().unwrap().hosts, Vec::<String>::new());
    assert!(!home.root().exists());
    std::fs::create_dir(home.root()).unwrap();
    assert_eq!(home.config().unwrap().hosts, Vec::<String>::new());
    let host = uuid::Uuid::new_v4().to_string();
    let target = root.path().join("target");
    std::fs::write(&target, format!("hosts = ['{host}']")).unwrap();
    std::os::unix::fs::symlink(target, home.config_path()).unwrap();
    assert!(home.config().is_err());
    assert!(home.allow(&host, None).is_err());
}

#[test]
fn an_invalid_runner_toml_names_where_without_echoing_the_line() {
    for (text, at) in [
        (
            "roots = [\"/work\"]\n\nhosts = \"sk-secret-value\"\n",
            "line 3, column 9",
        ),
        (
            "roots = [\"/work\"]\npath = \"sk-secret-value\n",
            "line 2, column ",
        ),
    ] {
        let message = parse_config(text).unwrap_err().message().to_owned();
        assert!(message.contains(at), "{message}");
        assert!(!message.contains("sk-secret"), "{message}");
    }
}

#[test]
fn edge_name_validation_enforces_safe_bounded_ascii() {
    for valid in ["a", "0", "prod", "us_east-1", "edge-0_a", &"a".repeat(64)] {
        assert!(validate_edge_name(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "",
        "-prod",
        "_prod",
        "Prod",
        "prod.1",
        "../evil",
        "a/b",
        "a\\b",
        "a b",
        "a\0b",
        "café",
        &"a".repeat(65),
    ] {
        assert!(validate_edge_name(invalid).is_err(), "{invalid:?}");
    }
}

fn sample_pubkey(seed: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join(seed);
    let mut out = Vec::new();
    crate::edge::key_command(&path, Some(false), &mut out).unwrap();
    String::from_utf8(out).unwrap().trim().to_owned()
}

#[test]
fn runner_toml_multi_edge_validation_rules() {
    let fp = "a".repeat(64);
    let h1 = "00000000-0000-4000-8000-000000000001";
    let h2 = "00000000-0000-4000-8000-000000000002";
    let k1 = sample_pubkey("k1");
    let k2 = sample_pubkey("k2");
    let u1 = format!("wss://relay-a.invalid/v1/prod/{fp}/{h1}");
    let u2 = format!("wss://relay-b.invalid/v1/staging/{fp}/{h2}");

    // Singular [edge] remains backward compatible.
    let singular = format!(
        "roots = ['/work']\nhosts = ['{h1}']\n[edge]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n[edge.host_keys]\n'{h1}' = '{k1}'\n"
    );
    let parsed = parse_config(&singular).unwrap();
    assert!(parsed.edge.is_some());
    assert!(parsed.edges.is_empty());

    // Named [edges.<name>] with distinct URLs and host_keys parses cleanly.
    let multi = format!(
        "roots = ['/work']\nhosts = ['{h1}', '{h2}']\n\
         [edges.prod]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n[edges.prod.host_keys]\n'{h1}' = '{k1}'\n\
         [edges.stage_1]\nurl = '{u2}'\nkey_file = '/k/r.key'\ntoken_file = '/k/b.tok'\n[edges.stage_1.host_keys]\n'{h2}' = '{k2}'\n"
    );
    let parsed = parse_config(&multi).unwrap();
    assert!(parsed.edge.is_none());
    assert_eq!(parsed.edges.len(), 2);

    // Ambiguous [edge] + non-empty [edges] is refused.
    let both = format!(
        "hosts = ['{h1}', '{h2}']\n\
         [edge]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n[edge.host_keys]\n'{h1}' = '{k1}'\n\
         [edges.staging]\nurl = '{u2}'\nkey_file = '/k/r.key'\ntoken_file = '/k/b.tok'\n[edges.staging.host_keys]\n'{h2}' = '{k2}'\n"
    );
    let err = parse_config(&both).unwrap_err();
    assert!(err.message().contains("both [edge] and [edges]"), "{err}");

    // Invalid edge names (path traversal, uppercase, leading dash) are refused.
    for bad_name in ["\"../escape\"", "\"BadName\"", "\"-lead\"", "\"a/b\""] {
        let bad = format!(
            "hosts = ['{h1}']\n[edges.{bad_name}]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n"
        );
        let err = parse_config(&bad).unwrap_err();
        assert!(
            err.message().contains("invalid edge name"),
            "{bad_name}: {err}"
        );
    }

    // Duplicate relay_url across edges is refused.
    let dup_url = format!(
        "hosts = ['{h1}', '{h2}']\n\
         [edges.a]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n[edges.a.host_keys]\n'{h1}' = '{k1}'\n\
         [edges.b]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/b.tok'\n[edges.b.host_keys]\n'{h2}' = '{k2}'\n"
    );
    let err = parse_config(&dup_url).unwrap_err();
    assert!(err.message().contains("duplicate edge relay url"), "{err}");

    // Duplicate host_key across edges is refused.
    let dup_key = format!(
        "hosts = ['{h1}', '{h2}']\n\
         [edges.a]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n[edges.a.host_keys]\n'{h1}' = '{k1}'\n\
         [edges.b]\nurl = '{u2}'\nkey_file = '/k/r.key'\ntoken_file = '/k/b.tok'\n[edges.b.host_keys]\n'{h2}' = '{k1}'\n"
    );
    let err = parse_config(&dup_key).unwrap_err();
    assert!(err.message().contains("duplicate edge host_key"), "{err}");

    // Non-loopback plaintext ws:// and relative token_file are refused per edge.
    let bad_ws = format!(
        "hosts = ['{h1}']\n[edges.a]\nurl = 'ws://example.com/v1/prod/{fp}/{h1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n"
    );
    assert!(parse_config(&bad_ws).is_err());

    let rel_token = format!(
        "hosts = ['{h1}']\n[edges.a]\nurl = '{u1}'\nkey_file = '/k/r.key'\ntoken_file = 'relative.tok'\n"
    );
    assert!(parse_config(&rel_token).is_err());
}

#[test]
fn allow_edge_pins_named_and_inferred_multi_edge_tables() {
    let dir = tempfile::tempdir().unwrap();
    let home = RunnerHome::of(dir.path(), &VersionTriple::current("test", "debug"));
    std::fs::create_dir(home.root()).unwrap();
    let fp = "a".repeat(64);
    let h1 = "00000000-0000-4000-8000-000000000001";
    let h2 = "00000000-0000-4000-8000-000000000002";
    let k1 = sample_pubkey("allow-k1");
    let k2 = sample_pubkey("allow-k2");
    std::fs::write(
        home.config_path(),
        format!(
            "[edges.prod]\nurl = 'wss://relay-a.invalid/v1/prod/{fp}/{h1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n\
             [edges.staging]\nurl = 'wss://relay-b.invalid/v1/staging/{fp}/{h2}'\nkey_file = '/k/r.key'\ntoken_file = '/k/b.tok'\n"
        ),
    )
    .unwrap();
    // Explicit edge name pins [edges.prod].
    assert!(home.allow_edge(h1, Some(&k1), Some("prod")).unwrap());
    // Omitted edge name infers unique matching edge [edges.staging].
    assert!(home.allow_edge(h2, Some(&k2), None).unwrap());
    // Duplicate host_key across edges is rejected before writing.
    assert!(home.allow_edge(h2, Some(&k1), Some("staging")).is_err());
    // Unknown edge name is rejected.
    assert!(home.allow_edge(h1, Some(&k1), Some("missing")).is_err());
    let statuses = crate::edge::edge_statuses(&home).unwrap();
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().all(|s| s.consented));

    // Mismatched --name: pinning h1 onto [edges.staging] (which targets h2) must fail
    // without modifying the global `hosts` allowlist or any edge's pinned keys!
    let k3 = sample_pubkey("allow-k3");
    let before = format!(
        "hosts = ['{h2}']\n\
         [edges.prod]\nurl = 'wss://relay-a.invalid/v1/prod/{fp}/{h1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/a.tok'\n[edges.prod.host_keys]\n'{h1}' = '{k1}'\n\
         [edges.staging]\nurl = 'wss://relay-b.invalid/v1/staging/{fp}/{h2}'\nkey_file = '/k/r.key'\ntoken_file = '/k/b.tok'\n[edges.staging.host_keys]\n'{h2}' = '{k2}'\n"
    );
    std::fs::write(home.config_path(), &before).unwrap();
    let mismatch = home.allow_edge(h1, Some(&k3), Some("staging")).unwrap_err();
    assert!(
        mismatch.message().contains("does not target host"),
        "{mismatch}"
    );
    assert_eq!(std::fs::read_to_string(home.config_path()).unwrap(), before);
    let after = home.config().unwrap();
    assert_eq!(after.hosts, vec![h2.to_owned()]);
}
