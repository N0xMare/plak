//! Exercise the compiled runner without starting its daemon or uplink.
#![allow(clippy::unwrap_used, reason = "test assertions")]
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Command;

const HOME: &str = "00000000-0000-4000-8000-000000000001";
const TOKEN: &str = "not-a-real-relay-credential";

fn cli(root: &Path, args: &[&str], success: bool) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_plak-runner"))
        .env("PLAK_HOME", root)
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(TOKEN));
        for key_name in ["edge/runner.key", "edge/prod.key", "edge/staging.key"] {
            if let Ok(key) = fs::read(root.join(key_name)) {
                assert!(!stream.windows(key.len()).any(|w| w == key));
            }
        }
    }
    assert_eq!(
        output.status.success(),
        success,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(if success {
        output.stdout
    } else {
        output.stderr
    })
    .unwrap()
}

#[test]
fn bootstrap_and_identify() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    // A production binary cannot synthesize evidence on a minimal Linux
    // image. Exercise the fail-closed CLI there; the runner unit tests drive
    // the complete enrollment with an injected, deterministic fingerprint.
    #[cfg(target_os = "linux")]
    if fs::read_to_string("/etc/machine-id")
        .ok()
        .is_none_or(|id| uuid::Uuid::parse_str(id.trim()).map_or(true, |id| id.is_nil()))
    {
        for args in [&["identity"][..], &["identity", "--json"]] {
            let error = cli(&root, args, false);
            assert!(error.contains("machine identity is unavailable"));
        }
        assert!(!root.join("runner").exists());
        return;
    }
    let run = |args: &[&str]| cli(&root, args, true);
    let text = run(&["identity"]);
    let fp = text
        .lines()
        .find_map(|l| l.strip_prefix("fingerprint "))
        .unwrap();
    assert_eq!(fp.len(), 64);
    assert!(
        fp.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    let blank = run(&["identity", "--json"]);
    for field in [
        "\"runner_id\":null",
        "\"runner_key\":null",
        "\"protocol\":11",
        fp,
    ] {
        assert!(blank.contains(field));
    }
    assert!(!root.join("runner/runner-id").exists());
    let peer = run(&["edge-key", "generate", "host.key"]);
    let template = format!("wss://relay.invalid/v1/test/{{fingerprint}}/{HOME}");
    let url = template.replace("{fingerprint}", fp);
    let init = |extra: &[&str], ok: bool| {
        let mut args = vec![
            "init-edge",
            "--home-id",
            HOME,
            "--host-key",
            peer.trim(),
            "--runner-name",
            "worker-1",
            "--token-file",
            "token",
            "--root",
            "/workspace",
        ];
        args.extend_from_slice(extra);
        cli(&root, &args, ok)
    };
    let token = root.join("token");
    fs::write(&token, TOKEN).unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(init(&["--url", &url], false).contains("token"));
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(init(&["--url", &url.replace("wss:", "ws:")], false).contains("relay"));
    let key = root.join("edge/runner.key");
    assert!(!key.exists());
    let report = init(&["--url-template", &template, "--json"], true);
    let public = run(&["edge-key", "public", "edge/runner.key"]);
    let hint = format!(
        "plak-host runner pair worker-1 --relay {url} --runner-key {}",
        public.trim()
    );
    assert!(report.contains(&hint));
    let config = root.join("runner/runner.toml");
    for path in [&config, &key] {
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    }
    assert_eq!(
        key.parent().unwrap().metadata().unwrap().mode() & 0o777,
        0o700
    );
    let first = fs::read(&key).unwrap();
    assert!(init(&["--url", &url, "--replace-key"], false).contains("--force"));
    assert!(init(&["--url", &url, "--force"], true).contains(&hint));
    assert_eq!(first, fs::read(&key).unwrap());
    assert!(run(&["identity", "--json"]).contains(public.trim()));
    assert!(run(&["identity", "--key-file", "host.key"]).contains(peer.trim()));
    init(&["--url", &url, "--force", "--replace-key"], true);
    assert_ne!(first, fs::read(&key).unwrap());
}

fn short_private_tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let dir = if temp.path().canonicalize().unwrap().as_os_str().len() > 45 {
        drop(temp);
        tempfile::Builder::new()
            .prefix("p")
            .tempdir_in("/tmp")
            .unwrap()
    } else {
        temp
    };
    let root = dir.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    (dir, root)
}

#[test]
fn multi_edge_init_status_identity_and_singular_conflict() {
    let (_temp, root) = short_private_tempdir();
    #[cfg(target_os = "linux")]
    if fs::read_to_string("/etc/machine-id")
        .ok()
        .is_none_or(|id| uuid::Uuid::parse_str(id.trim()).map_or(true, |id| id.is_nil()))
    {
        return;
    }

    let run = |args: &[&str]| cli(&root, args, true);
    let fail = |args: &[&str]| cli(&root, args, false);
    let fp = run(&["identity"])
        .lines()
        .find_map(|l| l.strip_prefix("fingerprint "))
        .unwrap()
        .to_owned();

    let host_a = "00000000-0000-4000-8000-000000000011";
    let host_b = "00000000-0000-4000-8000-000000000012";
    let peer_a = run(&["edge-key", "generate", "host-a.key"]);
    let peer_b = run(&["edge-key", "generate", "host-b.key"]);
    let tok_a = root.join("tok-a");
    let tok_b = root.join("tok-b");
    fs::write(&tok_a, TOKEN).unwrap();
    fs::write(&tok_b, "second-not-a-real-token").unwrap();
    fs::set_permissions(&tok_a, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&tok_b, fs::Permissions::from_mode(0o600)).unwrap();

    let tpl_a = format!("wss://relay-a.invalid/v1/prod/{{fingerprint}}/{host_a}");
    let tpl_b = format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{host_b}");

    // Enroll two named edges under [edges.prod] and [edges.staging].
    let out_a = run(&[
        "init-edge",
        "--name",
        "prod",
        "--runner-name",
        "workbox",
        "--home-id",
        host_a,
        "--host-key",
        peer_a.trim(),
        "--url-template",
        &tpl_a,
        "--token-file",
        "tok-a",
        "--root",
        "/workspace",
        "--json",
    ]);
    assert!(out_a.contains("\"edge\":\"prod\""), "{out_a}");
    assert!(out_a.contains("plak-host runner pair workbox "), "{out_a}");

    // Invalid edge name is refused.
    assert!(
        fail(&[
            "init-edge",
            "--name",
            "../evil",
            "--home-id",
            host_b,
            "--host-key",
            peer_b.trim(),
            "--url-template",
            &tpl_b,
            "--token-file",
            "tok-b",
        ])
        .contains("invalid edge name")
    );

    // Duplicate host_key across edges is refused without modifying runner.toml.
    let before = fs::read_to_string(root.join("runner/runner.toml")).unwrap();
    assert!(
        fail(&[
            "init-edge",
            "--name",
            "staging",
            "--home-id",
            host_b,
            "--host-key",
            peer_a.trim(),
            "--url-template",
            &tpl_b,
            "--token-file",
            "tok-b",
        ])
        .contains("duplicate edge host_key")
    );
    assert_eq!(
        fs::read_to_string(root.join("runner/runner.toml")).unwrap(),
        before
    );

    // Omitting --name when [edges] already exists fails closed.
    assert!(
        fail(&[
            "init-edge",
            "--home-id",
            host_b,
            "--host-key",
            peer_b.trim(),
            "--url-template",
            &tpl_b,
            "--token-file",
            "tok-b",
        ])
        .contains("--name")
    );

    // Second valid named edge succeeds without --force, creates its own default key,
    // and keeps runner.toml 0600.
    let out_b = run(&[
        "init-edge",
        "--name",
        "staging",
        "--home-id",
        host_b,
        "--host-key",
        peer_b.trim(),
        "--url-template",
        &tpl_b,
        "--token-file",
        "tok-b",
        "--json",
    ]);
    assert!(out_b.contains("\"edge\":\"staging\""), "{out_b}");
    assert_eq!(
        root.join("runner/runner.toml").metadata().unwrap().mode() & 0o777,
        0o600
    );
    let prod_key = root.join("edge/prod.key");
    let staging_key = root.join("edge/staging.key");
    assert!(prod_key.exists() && staging_key.exists());
    assert!(!root.join("edge/runner.key").exists());
    assert_eq!(prod_key.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(staging_key.metadata().unwrap().mode() & 0o777, 0o600);
    let pub_prod = run(&["edge-key", "public", "edge/prod.key"]);
    let pub_staging = run(&["edge-key", "public", "edge/staging.key"]);
    assert_ne!(pub_prod.trim(), pub_staging.trim());

    // Refuses --replace-key when pointing explicitly at another edge's key file.
    let prod_bytes = fs::read(&prod_key).unwrap();
    assert!(
        fail(&[
            "init-edge",
            "--name",
            "staging",
            "--home-id",
            host_b,
            "--host-key",
            peer_b.trim(),
            "--url-template",
            &tpl_b,
            "--token-file",
            "tok-b",
            "--key-file",
            "edge/prod.key",
            "--force",
            "--replace-key",
        ])
        .contains("shared with another configured edge")
    );
    assert_eq!(fs::read(&prod_key).unwrap(), prod_bytes);

    // `status` and `identity` clearly list both named edges without leaking tokens.
    let status = run(&["status"]);
    assert!(status.contains("edges (2)"), "{status}");
    assert!(
        status.contains("prod wss://relay-a.invalid/v1/prod/"),
        "{status}"
    );
    assert!(status.contains("host relay-a.invalid, stopped"), "{status}");
    assert!(
        status.contains("staging wss://relay-b.invalid/v1/staging/"),
        "{status}"
    );
    assert!(status.contains("host relay-b.invalid, stopped"), "{status}");
    assert!(!status.contains("second-not-a-real-token"));

    let id_text = run(&["identity"]);
    assert!(id_text.contains(&format!("fingerprint {fp}")), "{id_text}");
    assert!(
        id_text.contains("edge prod relay-a.invalid (stopped)"),
        "{id_text}"
    );
    assert!(
        id_text.contains("edge staging relay-b.invalid (stopped)"),
        "{id_text}"
    );
    assert!(!id_text.contains("second-not-a-real-token"));

    let id_json = run(&["identity", "--json"]);
    assert!(id_json.contains("\"name\":\"prod\""), "{id_json}");
    assert!(id_json.contains("\"name\":\"staging\""), "{id_json}");
    assert!(
        id_json.contains("\"relay_host\":\"relay-a.invalid\""),
        "{id_json}"
    );
    assert!(
        id_json.contains("\"relay_host\":\"relay-b.invalid\""),
        "{id_json}"
    );
    assert!(!id_json.contains("second-not-a-real-token"));

    // Unknown --name on `connect --edge` fails closed.
    assert!(fail(&["connect", "--edge", "--name", "unknown"]).contains("not configured"));

    // Separate home: singular [edge] (omitting --name) works and refuses --name cleanly.
    let (_s_temp, s_root) = short_private_tempdir();
    let s_tok = s_root.join("tok");
    fs::write(&s_tok, TOKEN).unwrap();
    fs::set_permissions(&s_tok, fs::Permissions::from_mode(0o600)).unwrap();
    let s_peer = cli(&s_root, &["edge-key", "generate", "host.key"], true);
    cli(
        &s_root,
        &[
            "init-edge",
            "--home-id",
            host_a,
            "--host-key",
            s_peer.trim(),
            "--url-template",
            &tpl_a,
            "--token-file",
            "tok",
            "--root",
            "/workspace",
        ],
        true,
    );
    let s_status = cli(&s_root, &["status"], true);
    assert!(
        s_status.contains("edge wss://relay-a.invalid/v1/prod/"),
        "{s_status}"
    );
    assert!(
        s_status.contains("host relay-a.invalid, stopped"),
        "{s_status}"
    );
    assert!(
        cli(
            &s_root,
            &[
                "init-edge",
                "--name",
                "staging",
                "--home-id",
                host_b,
                "--host-key",
                peer_b.trim(),
                "--url-template",
                &tpl_b,
                "--token-file",
                "tok",
                "--force",
            ],
            false,
        )
        .contains("singular [edge]")
    );
    assert!(
        cli(&s_root, &["connect", "--edge", "--name", "prod"], false).contains("singular [edge]")
    );
}

#[test]
fn connect_edge_all_supervises_locks_and_exits_cleanly_on_sigterm() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let (_short_temp, root) = short_private_tempdir();
    #[cfg(target_os = "linux")]
    if fs::read_to_string("/etc/machine-id")
        .ok()
        .is_none_or(|id| uuid::Uuid::parse_str(id.trim()).map_or(true, |id| id.is_nil()))
    {
        return;
    }

    let host_a = "00000000-0000-4000-8000-000000000021";
    let host_b = "00000000-0000-4000-8000-000000000022";
    let peer_a = cli(&root, &["edge-key", "generate", "host-a.key"], true);
    let peer_b = cli(&root, &["edge-key", "generate", "host-b.key"], true);
    let tok_a = root.join("tok-a");
    let tok_b = root.join("tok-b");
    fs::write(&tok_a, TOKEN).unwrap();
    fs::write(&tok_b, "second-supervisor-token").unwrap();
    fs::set_permissions(&tok_a, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&tok_b, fs::Permissions::from_mode(0o600)).unwrap();

    // Reserve closed loopback ports so reconnect attempts fail fast locally without DNS.
    let port_a = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let port_b = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let tpl_a = format!("ws://127.0.0.1:{port_a}/v1/prod/{{fingerprint}}/{host_a}");
    let tpl_b = format!("ws://127.0.0.1:{port_b}/v1/staging/{{fingerprint}}/{host_b}");

    cli(
        &root,
        &[
            "init-edge",
            "--name",
            "prod",
            "--home-id",
            host_a,
            "--host-key",
            peer_a.trim(),
            "--url-template",
            &tpl_a,
            "--token-file",
            "tok-a",
            "--root",
            "/workspace",
        ],
        true,
    );
    cli(
        &root,
        &[
            "init-edge",
            "--name",
            "staging",
            "--home-id",
            host_b,
            "--host-key",
            peer_b.trim(),
            "--url-template",
            &tpl_b,
            "--token-file",
            "tok-b",
        ],
        true,
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_plak-runner"))
        .env("PLAK_HOME", &root)
        .current_dir(&root)
        .args(["connect", "--edge", "--all"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        assert!(
            child.try_wait().unwrap().is_none(),
            "supervisor exited unexpectedly early"
        );
        let text = cli(&root, &["status"], true);
        if text.contains("prod ws://")
            && text.contains("staging ws://")
            && text.matches(", running)").count() == 2
        {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "supervisor did not report both edges running: {text}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.contains("edges (2)"), "{status}");

    // While `--all` runs, `--name prod` cannot race the same edge.
    let race = cli(&root, &["connect", "--edge", "--name", "prod"], false);
    assert!(race.contains("already running"), "{race}");

    // Send SIGTERM and verify clean graceful shutdown (exit 0) and lock release.
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < exit_deadline,
            "plak-runner connect --edge --all did not exit on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(exit_status.success(), "expected clean exit 0: {stderr}");
    assert!(!stderr.contains(TOKEN), "{stderr}");
    assert!(!stderr.contains("second-supervisor-token"), "{stderr}");

    let after = cli(&root, &["status"], true);
    assert_eq!(after.matches(", stopped)").count(), 2, "{after}");
}
