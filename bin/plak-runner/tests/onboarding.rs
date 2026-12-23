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
        if let Ok(key) = fs::read(root.join("edge/runner.key")) {
            assert!(!stream.windows(key.len()).any(|w| w == key));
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
            "--name",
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
