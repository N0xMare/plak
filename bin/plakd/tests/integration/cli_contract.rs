//! P0 binary contracts: real `plakd` process under isolated `PLAK_HOME`.
//!
//! These tests catch wiring/clap/path bugs that unit tests miss. No network.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test crate may unwrap"
)]

use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Barrier};

fn plak_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_plakd"))
}

#[cfg(feature = "web")]
#[test]
fn a_stdio_bridge_without_a_host_does_not_create_a_home_or_embed() {
    let root = tempfile::tempdir().unwrap();
    let mut child = publication_command(root.path(), &["host", "connect", "--stdio"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"frame\":\"hello\",\"proto\":13,\"binary_id\":\"fixture\",\"caps\":[]}\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"frame":"refused","kind":"bridge_unavailable","reason":"absent","retry_after_ms":500})
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no running host"),
        "{output:?}"
    );
    assert!(!root.path().join("home").exists());
    assert!(!root.path().join("xdg").exists());
}

#[cfg(feature = "web")]
#[test]
fn a_stdio_bridge_refuses_protocol_twelve_before_discovery() {
    let root = tempfile::tempdir().unwrap();
    let mut child =
        publication_command(root.path(), &["host", "connect", "--stdio", "--auto-start"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"frame\":\"hello\",\"proto\":12,\"binary_id\":\"fixture\",\"caps\":[]}\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"{\"frame\":\"refused\",\"kind\":\"version_mismatch\",\"host\":13,\"client\":12}\n",
    );
    assert!(!root.path().join("home").exists());
}

#[test]
fn the_normal_schema_and_build_info_identify_the_serving_binary() {
    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = publication_command(root.path(), args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let mut schema = run(&["wire", "schema"]);
    let build = run(&["version", "--build-info"]);
    assert_eq!(schema["wire_version"], 13);
    assert_eq!(schema["binary_id"], build["binary_id"]);
    assert_eq!(schema["binary_id"].as_str().unwrap().len(), 12);
    schema.as_object_mut().unwrap().remove("binary_id");
    schema.sort_all_objects();
    let schema = serde_json::to_vec(&schema).unwrap();
    assert_eq!(build["wire"]["number"], 13);
    assert_eq!(
        build["wire"]["schema_pin"],
        plakous::model::sha256_hex(&[&schema])
    );
    let output = publication_command(root.path(), &["wire", "schema", "--protocol", "13"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!root.path().join("home").exists());
}

#[cfg(not(feature = "web"))]
#[test]
fn an_omitted_host_bridge_reports_its_capability_without_creating_a_home() {
    let root = tempfile::tempdir().unwrap();
    let output = publication_command(root.path(), &["host", "connect", "--stdio"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("compiled without feature `web`"),
        "{output:?}"
    );
    assert!(!root.path().join("home").exists());
}

#[test]
fn removed_terminal_placement_refuses_before_creating_a_home_or_host() {
    let root = tempfile::tempdir().unwrap();
    let output = publication_command(
        root.path(),
        &[
            "--runner",
            "local",
            "--workspace",
            root.path().to_str().unwrap(),
        ],
    )
    .output()
    .unwrap();
    assert!(!output.status.success());
    assert!(output.status.code() == Some(2), "{output:?}");
    assert!(!root.path().join("home").exists());
    assert!(!root.path().join("xdg").exists());
}

fn publication_command(root: &std::path::Path, args: &[&str]) -> Command {
    let mut command = Command::new(plak_bin());
    command
        .current_dir(root)
        .env("PLAK_HOME", root.join("home"))
        .env("PLAK_TEST_STORAGE_CAPACITY", "available")
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("xdg"))
        .env_remove("PLAK_LOG")
        .env_remove("PLAK_TEST_SCRIPT")
        .env_remove("VISUAL")
        .env_remove("EDITOR");
    for key in [
        "OPENAI_API_KEY",
        "XAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
    ] {
        command.env_remove(key);
    }
    command.args(args);
    command
}

use super::gateway_process::GatewayProcess;

fn publication_gateway(root: &std::path::Path) -> (GatewayProcess, tempfile::TempDir) {
    GatewayProcess::configured(&mut publication_command(root, &[]), &root.join("home"))
}

#[test]
fn named_api_key_commands_ignore_environment_and_the_default_key_file() {
    use std::process::Stdio;
    let root = tempfile::tempdir().unwrap();
    let _gateway = publication_gateway(root.path());
    let mut child = publication_command(root.path(), &["key", "set", "openai/work"])
        .env("OPENAI_API_KEY", "synthetic-environment-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"synthetic-named-key\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let named = root.path().join("home/secrets/api/openai/work.secret");
    assert_eq!(
        std::fs::read_to_string(&named).unwrap(),
        "synthetic-named-key"
    );
    // This unsafe default would fail a validated read; it must not be inspected.
    std::fs::write(
        root.path().join("home/secrets/openai.key"),
        "synthetic-default-key",
    )
    .unwrap();
    for args in [
        vec!["key", "status", "openai/work"],
        vec!["status", "openai/work"],
        vec!["key", "clear", "openai/work"],
        vec!["key", "status", "openai/work"],
    ] {
        let output = publication_command(root.path(), &args)
            .env("OPENAI_API_KEY", "synthetic-environment-key")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in [
            "synthetic-environment-key",
            "synthetic-default-key",
            "synthetic-named-key",
        ] {
            assert!(!text.contains(secret), "key material escaped in output");
        }
        assert!(!text.contains("OPENAI_API_KEY"));
        assert!(!text.contains("shadow"));
    }
    assert!(!named.exists());
}

#[test]
fn publication_read_only_commands_leave_missing_home_untouched() {
    for args in [
        vec!["config", "show"],
        vec!["session", "check-binding", "--all"],
        vec!["session", "check-binding", "--gating"],
        vec!["wire", "schema"],
    ] {
        let root = tempfile::tempdir().unwrap();
        let out = publication_command(root.path(), &args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!root.path().join("home").exists(), "{args:?} created home");
        assert!(
            !root.path().join("xdg").exists(),
            "{args:?} created subscription state"
        );
    }
}

#[test]
fn publication_doctor_missing_optional_state_is_normal_first_run() {
    let root = tempfile::tempdir().unwrap();
    let out = publication_command(root.path(), &["doctor"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for label in [
        "Config",
        "Product db",
        "Runtime db",
        "Subagents db",
        "Home",
        "Secrets dir",
        "Sessions dir",
    ] {
        let row = stdout
            .lines()
            .find(|line| line.starts_with(&format!("{label}\t")))
            .unwrap();
        assert_eq!(row.split('\t').nth(1), Some("OK"), "{row}");
    }
}

#[test]
fn doctor_capacity_override_is_independent_of_the_model_and_test_volume() {
    for (capacity, severity, exit) in [
        ("available", "OK", 0),
        ("warning", "WARNING", 0),
        ("refused", "ERROR", 5),
    ] {
        let root = tempfile::tempdir().unwrap();
        let _gateway = publication_gateway(root.path());
        let out = publication_command(root.path(), &["doctor"])
            .env_remove("PLAK_TEST_MODEL")
            .env("PLAK_TEST_STORAGE_CAPACITY", capacity)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(exit),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let row = stdout
            .lines()
            .find(|row| row.starts_with("Home free space\t"))
            .unwrap();
        assert_eq!(row.split('\t').nth(1), Some(severity), "{row}");
    }
}

#[test]
fn publication_doctor_uses_account_and_acronym_labels() {
    let root = tempfile::tempdir().unwrap();
    let out = publication_command(root.path(), &["doctor"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for label in [
        "OAuth codex",
        "OAuth grok",
        "OAuth claude",
        "OpenRouter catalog",
    ] {
        assert!(
            stdout
                .lines()
                .any(|line| line.starts_with(&format!("{label}\t"))),
            "missing {label}: {stdout}"
        );
    }
}

#[test]
fn publication_missing_session_is_usage_without_creating_state() {
    for verb in ["show", "log"] {
        let root = tempfile::tempdir().unwrap();
        let out = publication_command(root.path(), &["session", verb, "abcd"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("no session in this workspace starts with `abcd`")
        );
        assert!(!root.path().join("home").exists());
    }
}

#[test]
fn publication_obsolete_reference_command_is_refused_without_state() {
    let root = tempfile::tempdir().unwrap();
    let out = publication_command(root.path(), &["session", "reference", "missing.json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "plakd: unknown command; run `plakd help` for the command list\n"
    );
    assert!(!root.path().join("home").exists());
}

#[test]
fn publication_user_refusals_are_usage() {
    for args in [
        vec!["session", "show", "abc"],
        vec!["key", "status", "codex"],
        vec!["config", "set", "skills.enabled", "maybe"],
        vec!["state", "prune-legacy"],
        vec!["tree", "release", "some-tree"],
        vec!["session", "check-binding", "--gating", "--all"],
    ] {
        let root = tempfile::tempdir().unwrap();
        let out = publication_command(root.path(), &args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn publication_config_init_pins_nothing_and_preserves_existing_file() {
    let root = tempfile::tempdir().unwrap();
    let out = publication_command(root.path(), &["config", "init"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let path = root.path().join("home/config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# enabled = true"));
    let parsed: toml::Value = toml::from_str(&text).unwrap();
    // Section headers stay live so an uncommented key lands in its section;
    // every section is empty.
    assert!(
        parsed
            .as_table()
            .unwrap()
            .values()
            .all(|section| section.as_table().is_some_and(toml::Table::is_empty)),
        "template pins keys: {text}"
    );
    let out = publication_command(root.path(), &["config", "init"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
}

#[test]
fn publication_config_edit_accepts_visual_with_arguments() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let editor = root.path().join("editor stub");
    std::fs::write(
        &editor,
        "#!/bin/sh\n[ \"$1\" = --wait ] || exit 9\nprintf '# edited\\n' >> \"$2\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o700)).unwrap();
    for variable in ["VISUAL", "EDITOR"] {
        let out = publication_command(root.path(), &["config", "edit"])
            .env(variable, format!("'{}' --wait", editor.display()))
            .env(
                "EDITOR",
                if variable == "VISUAL" {
                    "false".to_owned()
                } else {
                    format!("'{}' --wait", editor.display())
                },
            )
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.path().join("home/config.toml"))
            .unwrap()
            .matches("# edited")
            .count(),
        2
    );
}

#[test]
fn publication_config_edit_without_editor_or_terminal_is_usage() {
    let root = tempfile::tempdir().unwrap();
    let out = publication_command(root.path(), &["config", "edit"])
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("set VISUAL or EDITOR"));
    assert!(!root.path().join("home").exists());
}

#[test]
fn publication_single_account_status_names_repair() {
    let root = tempfile::tempdir().unwrap();
    let _gateway = publication_gateway(root.path());
    let out = publication_command(root.path(), &["status", "codex"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(stdout(&out).contains("codex: credential=signed-out"));
}

#[test]
fn publication_run_checks_signed_out_before_compatibility() {
    let root = tempfile::tempdir().unwrap();
    let _gateway = publication_gateway(root.path());
    let out = publication_command(
        root.path(),
        &["run", "--account", "codex", "--model", "test", "--", "task"],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("signed out"), "{stderr}");
    assert!(!stderr.contains("compatibility notice"), "{stderr}");
}

#[test]
fn publication_removed_spellings_name_unambiguous_replacements() {
    for verb in ["login", "logout", "refresh", "models", "status"] {
        let root = tempfile::tempdir().unwrap();
        let out = publication_command(root.path(), &[verb, "xai"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("`xai` is ambiguous: use `grok`"));
    }
    {
        let (key, dotted) = ("compaction_enabled", "compaction.enabled");
        let root = tempfile::tempdir().unwrap();
        let out = publication_command(root.path(), &["config", "set", key, "false"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(dotted));
    }
}

fn expected_version_label() -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut digest = String::new();
    for byte in Sha256::digest(std::fs::read(plak_bin()).unwrap()) {
        write!(&mut digest, "{byte:02x}").unwrap();
    }
    let maintainer = if cfg!(feature = "maintainer") {
        "maintainer "
    } else {
        ""
    };
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let hooks = if cfg!(feature = "test-support") {
        "; test-hooks"
    } else {
        ""
    };
    format!(
        "{} ({maintainer}{profile}; binary {}{hooks})",
        env!("CARGO_PKG_VERSION"),
        &digest[..12]
    )
}

fn make_private_home(home: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))
            .expect("make isolated PLAK_HOME private");
    }
}

fn local_command(home: &std::path::Path) -> Command {
    make_private_home(home);
    let mut command = Command::new(plak_bin());
    command
        .env("PLAK_TEST_STORAGE_CAPACITY", "available")
        .env("PLAK_HOME", home)
        .env("HOME", home) // some paths fall back to HOME
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .current_dir(home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY");
    command
}

fn local_gateway(home: &std::path::Path) -> (GatewayProcess, tempfile::TempDir) {
    GatewayProcess::configured(&mut local_command(home), home)
}

fn run_plak(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    local_command(home)
        .args(args)
        .output()
        .expect("spawn plakd")
}

fn durable_home_files(home: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn collect(
        root: &std::path::Path,
        current: &std::path::Path,
        out: &mut Vec<(PathBuf, Vec<u8>)>,
    ) {
        if !current.exists() {
            return;
        }
        for entry in std::fs::read_dir(current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, out);
            } else if !path.to_string_lossy().contains(".sqlite3") {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(path).unwrap(),
                ));
            }
        }
    }
    let mut files = Vec::new();
    collect(home, home, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[test]
fn session_show_uses_read_only_entry_even_with_diagnostics_enabled() {
    let dir = isolated_home_dir();
    let home = dir.path();
    make_private_home(home);
    let paths = plakd::home::paths::PlakPaths::explicit(home.to_path_buf());
    paths.ensure_layout().unwrap();
    let mut store = plakd::store::ProductStore::open(&paths).unwrap();
    let mut record = plakd::store::sessions::SessionRecord::new(home.to_path_buf());
    store.commit(&mut record).unwrap();
    drop(store);
    let event_path = paths.session_events_file(&record.id);
    std::fs::create_dir_all(event_path.parent().unwrap()).unwrap();
    std::fs::write(&event_path, b"").unwrap();
    let before = durable_home_files(home);
    let before_revision = record.store_revision;
    let before_schema: i64 = rusqlite::Connection::open_with_flags(
        paths.product_database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row("PRAGMA schema_version", [], |row| row.get(0))
    .unwrap();

    let output = Command::new(plak_bin())
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .current_dir(home)
        .env("PLAK_LOG", "info")
        .args(["session", "show", &record.id])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains(&format!("Session {}", record.id)));
    assert!(text.contains("Events        0"));
    assert!(text.contains("Tree store absent"));
    assert!(!home.join("logs/plak.log").exists());
    assert_eq!(
        durable_home_files(home),
        before,
        "show changed durable home state"
    );
    assert_eq!(
        plakd::store::ProductStore::inspect_session_read_only(&paths, &record.id)
            .unwrap()
            .store_revision,
        before_revision
    );
    let after_schema: i64 = rusqlite::Connection::open_with_flags(
        paths.product_database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row("PRAGMA schema_version", [], |row| row.get(0))
    .unwrap();
    assert_eq!(after_schema, before_schema);
}

#[test]
fn session_show_and_log_accept_an_unambiguous_prefix_in_the_workspace() {
    let dir = isolated_home_dir();
    let home = dir.path();
    make_private_home(home);
    let paths = plakd::home::paths::PlakPaths::explicit(home.to_path_buf());
    paths.ensure_layout().unwrap();
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut store = plakd::store::ProductStore::open(&paths).unwrap();
    let mut record = plakd::store::sessions::SessionRecord::new(workspace.clone());
    store.commit(&mut record).unwrap();
    drop(store);
    let event_path = paths.session_events_file(&record.id);
    std::fs::create_dir_all(event_path.parent().unwrap()).unwrap();
    std::fs::write(&event_path, b"").unwrap();
    let run = |args: &[&str], cwd: &std::path::Path| {
        Command::new(plak_bin())
            .env("PLAK_HOME", home)
            .env("HOME", home)
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap()
    };
    let prefix = &record.id[..8];

    let shown = run(&["session", "show", prefix], &workspace);
    assert!(shown.status.success(), "{}", stderr(&shown));
    assert!(stdout(&shown).contains(&format!("Session {}", record.id)));
    let logged = run(&["session", "log", prefix], &workspace);
    assert!(logged.status.success(), "{}", stderr(&logged));
    assert!(stdout(&logged).contains("No observational events recorded"));

    let elsewhere = run(&["session", "show", prefix], home);
    assert!(!elsewhere.status.success());
    assert!(
        stderr(&elsewhere).contains(&format!(
            "no session in this workspace starts with `{prefix}`"
        )),
        "{}",
        stderr(&elsewhere)
    );
    let short = run(&["session", "show", &record.id[..3]], &workspace);
    assert!(!short.status.success());
    assert!(
        stderr(&short).contains("is too short"),
        "{}",
        stderr(&short)
    );
}

#[test]
fn session_show_missing_home_does_not_create_product_state() {
    let dir = isolated_home_dir();
    let missing = dir.path().join("missing");
    let output = Command::new(plak_bin())
        .env("PLAK_HOME", &missing)
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .env("PLAK_LOG", "info")
        .args(["session", "show", "00000000-0000-4000-8000-000000000001"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!missing.exists(), "show created an absent product home");
}

#[test]
fn session_show_leaves_an_incompatible_runtime_store_untouched() {
    let dir = isolated_home_dir();
    let home = dir.path();
    make_private_home(home);
    let paths = plakd::home::paths::PlakPaths::explicit(home.to_path_buf());
    paths.ensure_layout().unwrap();
    let mut store = plakd::store::ProductStore::open(&paths).unwrap();
    let mut record = plakd::store::sessions::SessionRecord::new(home.to_path_buf());
    store.commit(&mut record).unwrap();
    drop(store);
    install_unsupported_runtime_schema_13(&paths.runtime_database());
    let before = durable_home_files(home);

    let output = Command::new(plak_bin())
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .current_dir(home)
        .env("PLAK_LOG", "info")
        .args(["session", "show", &record.id])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("Recorded head  unavailable"));
    assert!(paths.runtime_database().exists());
    assert_eq!(durable_home_files(home), before);
    let version: i64 = rusqlite::Connection::open_with_flags(
        paths.runtime_database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row("PRAGMA user_version", [], |row| row.get(0))
    .unwrap();
    assert_eq!(version, 13);
}

fn install_unsupported_runtime_schema_13(path: &std::path::Path) {
    std::fs::create_dir_all(path.parent().unwrap()).expect("predecessor fixture parent");
    let connection = rusqlite::Connection::open(path).expect("predecessor fixture");
    connection
        .pragma_update(None, "application_id", 0x504c_4b35_i64)
        .expect("predecessor application identity");
    connection
        .pragma_update(None, "user_version", 13_i64)
        .expect("predecessor schema identity");
    connection
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
        .expect("predecessor durability pragmas");
    drop(connection);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("private predecessor fixture");
    }
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn isolated_home_dir() -> tempfile::TempDir {
    let base = std::env::current_dir()
        .expect("cwd")
        .join("target/plakd-cli-test-homes");
    std::fs::create_dir_all(&base).expect("cli test home base");
    tempfile::tempdir_in(&base).expect("isolated cli home")
}

#[test]
fn version_prints_the_build_label_and_update_is_not_a_verb() {
    let dir = isolated_home_dir();
    let home = dir.path();

    let out = run_plak(home, &["version"]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(
        stdout(&out),
        format!("plakd {}\n", expected_version_label())
    );

    let out = run_plak(home, &["update"]);
    assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));
}

#[test]
fn version_and_help_stay_read_only_and_never_write_binary_ids() {
    let help_dir = isolated_home_dir();
    let help_home = help_dir.path();
    let help_out = run_plak(help_home, &["--help"]);
    assert!(help_out.status.success(), "stderr={}", stderr(&help_out));
    assert!(
        !help_home.join("binary-ids").exists(),
        "--help must never write binary-ids to home"
    );

    let version_dir = isolated_home_dir();
    let version_home = version_dir.path();
    let version_out = run_plak(version_home, &["--version"]);
    assert!(
        version_out.status.success(),
        "stderr={}",
        stderr(&version_out)
    );
    assert_eq!(
        stdout(&version_out),
        format!("plakd {}\n", expected_version_label())
    );
    assert!(
        !version_home.join("binary-ids").exists(),
        "--version is an inspection command and must never write binary-ids"
    );

    // Missing home must never be created by --version.
    let parent = isolated_home_dir();
    let missing_home = parent.path().join("does-not-exist");
    let missing_out = Command::new(plak_bin())
        .env("PLAK_HOME", &missing_home)
        .env("HOME", parent.path())
        .arg("--version")
        .output()
        .expect("spawn plakd");
    assert!(
        missing_out.status.success(),
        "stderr={}",
        stderr(&missing_out)
    );
    assert!(
        !missing_home.exists(),
        "--version must not create a missing home"
    );
}

/// Spec 02 §3.2: the help pages are static files, and what the binary prints
/// is those files byte for byte — the global page with its version line filled
/// in and its maintainer block gated by the feature, every command page
/// verbatim. This is the oracle that lets the pages move between renderers.
#[test]
fn help_output_is_the_shipped_page_files_byte_for_byte() {
    let dir = isolated_home_dir();
    let home = dir.path();

    let mut expected_global =
        include_str!("../../help/global.txt").replace("{version}", &expected_version_label());
    if cfg!(feature = "maintainer") {
        expected_global.push_str(include_str!("../../help/global-maintainer.txt"));
    }
    expected_global.push_str(include_str!("../../help/global-tail.txt"));
    assert_eq!(
        stdout(&run_plak(home, &["help"])),
        expected_global,
        "plakd help is not bin/plakd/help/global.txt"
    );

    let mut pages: Vec<(&str, &str)> = vec![
        ("login", include_str!("../../help/login.txt")),
        ("logout", include_str!("../../help/logout.txt")),
        ("status", include_str!("../../help/status.txt")),
        ("refresh", include_str!("../../help/refresh.txt")),
        ("key", include_str!("../../help/key.txt")),
        ("run", include_str!("../../help/run.txt")),
        ("agent", include_str!("../../help/agent.txt")),
        ("config", include_str!("../../help/config.txt")),
        ("doctor", include_str!("../../help/doctor.txt")),
        ("usage", include_str!("../../help/usage.txt")),
        ("session", include_str!("../../help/session.txt")),
        ("state", include_str!("../../help/state.txt")),
        ("tree", include_str!("../../help/tree.txt")),
        ("telemetry", include_str!("../../help/telemetry.txt")),
    ];
    if cfg!(feature = "maintainer") {
        pages.extend([
            ("fork", include_str!("../../help/fork.txt")),
            ("compact", include_str!("../../help/compact.txt")),
            ("models", include_str!("../../help/models.txt")),
            (
                "compatibility",
                include_str!("../../help/compatibility.txt"),
            ),
        ]);
    }
    for (command, page) in pages {
        assert_eq!(
            stdout(&run_plak(home, &[command, "--help"])),
            page,
            "plakd {command} --help is not bin/plakd/help/{command}.txt"
        );
    }
}

/// A bare product verb prints its own help on stdout and exits 0; a bare leaf
/// prints the help of the group that owns it. Nothing here is a clap error.
#[test]
fn bare_product_commands_print_their_help_and_exit_zero() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let mut cases: Vec<(&[&str], &str)> = vec![
        (&["logout"], "logout"),
        (&["refresh"], "refresh"),
        (&["run"], "run"),
        (&["wire"], "wire"),
        (&["login"], "login"),
        (&["key"], "key"),
        (&["key", "set"], "key"),
        (&["key", "clear"], "key"),
        (&["config"], "config"),
        (&["config", "set"], "config"),
        (&["session"], "session"),
        (&["state"], "state"),
        (&["tree"], "tree"),
        (&["tree", "release"], "tree"),
        (&["session", "show"], "session"),
        (&["session", "log"], "session"),
        (&["telemetry"], "telemetry"),
        (&["telemetry", "sql"], "telemetry"),
        (&["models"], "models"),
    ];
    if cfg!(feature = "maintainer") {
        cases.extend::<Vec<(&[&str], &str)>>(vec![
            (&["fork"], "fork"),
            (&["compact"], "compact"),
            (&["compatibility"], "compatibility"),
        ]);
    }
    for (argv, group) in cases {
        let bare = run_plak(home, argv);
        assert!(
            bare.status.success(),
            "bare `plakd {}` must exit 0: {}",
            argv.join(" "),
            stderr(&bare)
        );
        let help = run_plak(home, &[group, "--help"]);
        assert!(help.status.success(), "{}", stderr(&help));
        assert_eq!(
            stdout(&bare),
            stdout(&help),
            "bare `plakd {}` must print `plakd {group} --help`",
            argv.join(" ")
        );
        assert!(
            !stdout(&bare).contains("No detailed help"),
            "`plakd {}` hit the no-help arm",
            argv.join(" ")
        );
    }
}

/// `--effort none` on a route that publishes it is reconstructed. With no key
/// the run stops at authentication (exit 3) after that, not at the old
/// unknown-effort refusal (exit 5).
#[test]
fn api_effort_none_is_reconstructed_before_the_missing_key_refusal() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let _gateway = local_gateway(home);
    for (account, model, key_line) in [
        ("openai", "gpt-6-luna", "OpenAI API key is not set"),
        ("xai-api", "grok-4.3", "xAI API key is not set"),
    ] {
        let out = run_plak_without_provider(
            home,
            &[
                "run",
                "--account",
                account,
                "--model",
                model,
                "--effort",
                "none",
                "--print-session-id",
                "--",
                "Reply OK",
            ],
        );
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(3), "{account}: {err}");
        assert!(err.contains(key_line), "{account}: {err}");
        assert!(
            !err.to_ascii_lowercase().contains("effort is unknown"),
            "{account}: {err}"
        );
        assert!(
            stdout(&out).contains("session_id="),
            "{account}: {}",
            stdout(&out)
        );
    }
}

/// A model whose ladder omits `none` refuses it at admission, before a session
/// or any provider call.
#[test]
fn anthropic_effort_none_is_usage_before_inference() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let out = run_plak_without_provider(
        home,
        &[
            "run",
            "--account",
            "anthropic",
            "--model",
            "claude-haiku-5-5",
            "--effort",
            "none",
            "--",
            "Reply OK",
        ],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains(
            "anthropic model `claude-haiku-5-5` requires --effort low|medium|high|xhigh|max"
        ),
        "{err}"
    );
    assert!(!stdout(&out).contains("session_id="), "{}", stdout(&out));
}

fn run_plak_without_provider(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    make_private_home(home);
    Command::new(plak_bin())
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .current_dir(home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("PLAK_TEST_MODEL")
        .env_remove("PLAK_TEST_SCRIPT")
        .env_remove("PLAK_TEST_FAULTS")
        .args(args)
        .output()
        .expect("spawn plakd")
}

/// `telemetry prune` mutates the store: a bare run refuses (exit 2, Usage).
#[test]
fn bare_telemetry_prune_refuses_without_a_bound_or_yes() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let out = run_plak(home, &["telemetry", "prune"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--yes"), "{}", stderr(&out));
}

/// The legacy `plakd auth` tree and `plakd config path` are retired.
#[test]
fn retired_verbs_are_absent() {
    let dir = isolated_home_dir();
    let home = dir.path();
    for argv in [
        &["auth"][..],
        &["auth", "status", "codex"][..],
        &["auth", "login", "codex"][..],
        &["auth", "logout-local", "codex"][..],
        &["config", "path"][..],
        &["telemetry", "views"][..],
    ] {
        let out = run_plak(home, argv);
        assert!(
            !out.status.success(),
            "retired `plakd {}` still runs",
            argv.join(" ")
        );
    }
}

#[test]
fn config_init_show_set_path_round_trip() {
    let dir = isolated_home_dir();
    let home = dir.path();

    let out = run_plak(home, &["config", "init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Created") || stdout(&out).contains("Already exists:"));

    // `config show` prints `config_path=<file>` on its first line (`config path` is retired).
    let out = run_plak(home, &["config", "show"]);
    assert!(out.status.success());
    let path = stdout(&out)
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("config_path="))
        .unwrap_or_default()
        .trim()
        .to_owned();
    assert!(
        path.contains("config.toml"),
        "unexpected config path: {path}"
    );
    assert!(
        path.starts_with(home.to_string_lossy().as_ref()) || std::path::Path::new(&path).exists(),
        "config path should live under PLAK_HOME: {path}"
    );

    // the closed key list. Bare tuple keys are gone with `[default]`.
    for (key, value) in [
        ("skills.enabled", "false"),
        ("jobs.foreground_seconds", "4"),
        ("orchestration.max_children", "4"),
        ("roster.working_set", ""),
        ("compaction.enabled", "false"),
    ] {
        let out = run_plak(home, &["config", "set", key, value]);
        assert!(out.status.success(), "{key}: {}", stderr(&out));
    }
    for key in [
        "account",
        "model",
        "default.account",
        "roster.review",
        "orchestration.child_may_spawn",
    ] {
        let out = run_plak(home, &["config", "set", key, "grok"]);
        assert!(!out.status.success(), "{key} must not be settable");
        assert!(
            stderr(&out).contains("unknown config key"),
            "{key}: {}",
            stderr(&out)
        );
    }
    // templates are never authored through `plakd config set`.
    let out = run_plak(home, &["config", "set", "agent.review.account", "grok"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("templates are file-authored"),
        "{}",
        stderr(&out)
    );
    // The working set names template files; an absent file is a load error.
    let out = run_plak(home, &["config", "set", "roster.working_set", "absent"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("names no template file absent.toml"),
        "{}",
        stderr(&out)
    );

    let out = run_plak(home, &["config", "show"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("[orchestration]"), "{text}");
    assert!(text.contains("max_children = 4"), "{text}");
    assert!(text.contains("foreground_seconds = 4"), "{text}");
    assert!(text.contains("enabled = false"), "{text}");
    // Secrets must never appear in config show.
    assert!(!text.to_ascii_lowercase().contains("sk-"));
}

#[test]
fn doctor_and_session_list_and_key_status() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let _ = run_plak(home, &["config", "init"]);
    let _gateway = local_gateway(home);

    let out = run_plak(home, &["doctor"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("plakd doctor") || text.contains("Version"),
        "{text}"
    );
    assert!(
        text.contains("Sessions dir") || text.contains("Home"),
        "{text}"
    );

    let out = run_plak(home, &["session", "list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "No sessions in this workspace.");

    let out = run_plak(home, &["key", "status"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("openai") || text.contains("missing"),
        "{text}"
    );
}

#[test]
fn doctor_accepts_current_config_without_a_hypothetical_downgrade_warning() {
    let home = isolated_home_dir();
    std::fs::write(
        home.path().join("config.toml"),
        "[host]\nresume_after_loss = \"continue\"\n[runners]\n[web]\n",
    )
    .unwrap();
    let _gateway = local_gateway(home.path());
    let out = run_plak(home.path(), &["doctor"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains("Config compat"), "{text}");
    assert!(!text.contains("0.0.4-only keys"), "{text}");
}

#[test]
fn doctor_json_reports_runtime_store_admission() {
    use serde_json::{Value, json};

    let home = isolated_home_dir();
    let _gateway = local_gateway(home.path());
    let paths = plakd::home::paths::PlakPaths::explicit(home.path().to_path_buf());
    std::fs::write(
        home.path().join("config.toml"),
        "[runtime_store]\nmax_sessions = 2\nmax_checkpoints = 80\nmax_objects = 80\nmax_object_bytes = 80\n",
    )
    .unwrap();
    let doctor = |result: &str| {
        let out = run_plak(home.path(), &["doctor", "--json"]);
        assert_eq!(out.status.success(), result != "full", "{}", stderr(&out));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["version"], 1);
        let rows = report["checks"].as_array().unwrap();
        assert!(
            rows.iter()
                .filter(|row| row["check"] != "runtime_store")
                .all(|row| row.get("admission").is_none())
        );
        let row = rows
            .iter()
            .find(|row| row["check"] == "runtime_store")
            .unwrap();
        assert_eq!(row["result"], result, "{row}");
        row.clone()
    };
    assert!(doctor("empty").get("admission").is_none());

    std::fs::create_dir_all(paths.state_dir()).unwrap();
    plakous::sessions::SessionBackend::sqlite(paths.runtime_database()).unwrap();
    let connection = rusqlite::Connection::open(paths.runtime_database()).unwrap();
    connection
        .execute("UPDATE store_meta SET checkpoints=60 WHERE id=1", [])
        .unwrap();
    let child = doctor("nearly_full");
    assert_eq!(child["admission"]["percent"], 85);
    assert_eq!(child["admission"]["held"], json!(["child"]));

    connection
        .execute(
            "UPDATE store_meta SET sessions=2, checkpoints=0 WHERE id=1",
            [],
        )
        .unwrap();
    let sessions_full = doctor("full");
    assert_eq!(sessions_full["admission"]["percent"], 100);
    assert_eq!(
        sessions_full["admission"]["held"],
        json!(["child", "ordinary"])
    );

    connection
        .execute(
            "UPDATE store_meta SET sessions=2, checkpoints=75, objects=60 WHERE id=1",
            [],
        )
        .unwrap();
    let thresholds = json!({"ordinary": 70, "child": 60, "settlement": 75});
    let full = doctor("full");
    assert_eq!(
        full["admission"],
        json!({
            "percent": 107,
            "held": ["child", "ordinary", "settlement"],
            "bounds": [
                {"name": "sessions", "used": 2, "limit": 2, "thresholds": null,
                 "held": ["child", "ordinary"]},
                {"name": "checkpoints", "used": 75, "limit": 80, "thresholds": thresholds,
                 "held": ["child", "ordinary", "settlement"]},
                {"name": "objects", "used": 60, "limit": 80, "thresholds": thresholds,
                 "held": ["child"]},
                {"name": "object_bytes", "used": 0, "limit": 80, "thresholds": thresholds,
                 "held": []},
            ],
        })
    );
    assert!(
        full["detail"].as_str().unwrap().contains(
            ": 107% of where new work stops; sessions 2/2 (no reserve); checkpoints 75/80 (new work stops at 70, child agents' at 60, settlement at 75)"
        )
    );
}

#[test]
fn doctor_json_distinguishes_missing_and_refused_runtime_audits() {
    let home = isolated_home_dir();
    let _gateway = local_gateway(home.path());
    let paths = plakd::home::paths::PlakPaths::explicit(home.path().to_path_buf());
    for (severity, result) in [("ok", "missing"), ("error", "refused")] {
        if severity == "error" {
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            std::fs::write(paths.runtime_database(), b"not a runtime database").unwrap();
        }
        let out = run_plak(home.path(), &["doctor", "--json", "--audit-runtime"]);
        assert_eq!(out.status.success(), severity == "ok", "{}", stderr(&out));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let checks = report["checks"].as_array().unwrap();
        let store = checks
            .iter()
            .find(|row| row["check"] == "runtime_store")
            .unwrap();
        assert!(store.get("admission").is_none());
        let row = checks
            .iter()
            .find(|row| row["check"] == "runtime_audit")
            .unwrap();
        assert_eq!(row["severity"], severity);
        assert_eq!(row["result"], result);
    }
}

#[test]
fn key_clear_fails_closed_when_gateway_env_still_wins() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let _gateway = GatewayProcess::configured(
        local_command(home).env("OPENROUTER_API_KEY", "synthetic-gateway-env-key"),
        home,
    );
    let out = local_command(home)
        .args(["key", "status", "openrouter"])
        .output()
        .expect("spawn plakd");
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("openrouter: credential=ready source=environment"),
        "{text}"
    );
    assert!(!text.contains("synthetic-gateway-env-key"), "{text}");

    let clear = local_command(home)
        .args(["key", "clear", "openrouter"])
        .output()
        .expect("spawn plakd");
    assert!(
        !clear.status.success(),
        "env-shadowed clear must fail closed"
    );
    let err = stderr(&clear);
    assert!(err.contains("OPENROUTER_API_KEY"), "{err}");
    assert!(err.contains("gateway environment variable"), "{err}");
}

#[test]
fn session_mutations_require_confirmation_and_context_never_guesses() {
    let dir = isolated_home_dir();
    let home = dir.path();

    let fork = run_plak(home, &["fork", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"]);
    assert!(!fork.status.success());
    let fork_error = stderr(&fork);
    if cfg!(feature = "maintainer") {
        assert_eq!(fork.status.code(), Some(2), "{fork_error}");
        assert!(fork_error.contains("confirmation"), "{fork_error}");
        assert!(fork_error.contains("--yes"), "{fork_error}");
    } else {
        assert_eq!(fork.status.code(), Some(2), "{fork_error}");
        assert!(fork_error.contains("unknown command"), "{fork_error}");
    }

    let compact = run_plak(home, &["compact", "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"]);
    assert!(!compact.status.success());
    if cfg!(feature = "maintainer") {
        assert_eq!(compact.status.code(), Some(2));
        assert!(stderr(&compact).contains("--yes"));
    } else {
        assert_eq!(compact.status.code(), Some(2), "{}", stderr(&compact));
        assert!(
            stderr(&compact).contains("unknown command"),
            "{}",
            stderr(&compact)
        );
    }

    let usage = run_plak(home, &["usage"]);
    assert!(!usage.status.success());
    assert!(stderr(&usage).contains("gateway_unavailable:"));
    assert_eq!(stdout(&usage), "");
    let _gateway = local_gateway(home);
    let usage = run_plak(home, &["usage"]);
    assert!(usage.status.success(), "{}", stderr(&usage));
    let limits = stdout(&usage);
    assert!(
        limits.contains("Cost:") && limits.contains("not available"),
        "{limits}"
    );
    assert!(!limits.contains("$0"), "{limits}");
    assert!(
        limits.contains("Turn tokens and context capacity"),
        "{limits}"
    );
}

#[test]
fn bare_plak_prints_help_without_creating_product_state() {
    let dir = isolated_home_dir();
    let home = dir.path();
    // Bare invocation is useful in pipes and never starts a runtime.
    let out = Command::new(plak_bin())
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .current_dir(home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("spawn");
    assert!(out.status.success());
    assert!(stdout(&out).contains("host        Serve"));
    assert_eq!(out.stderr, [] as [u8; 0]);
    assert!(!home.join("state").exists());
}

#[test]
fn real_binary_refuses_unsupported_runtime_without_moving_state() {
    let dir = isolated_home_dir();
    let runtime =
        plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf()).runtime_database();
    install_unsupported_runtime_schema_13(&runtime);
    let before = std::fs::read(&runtime).unwrap();
    let output = run_plak(dir.path(), &["session", "list"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("was created by an incompatible plakd build"),
        "{}",
        stderr(&output)
    );
    assert!(
        !plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf())
            .product_database()
            .exists()
    );
    assert_eq!(std::fs::read(&runtime).unwrap(), before);
}

#[test]
fn acceptance_fixture_creates_exact_empty_current_runtime() {
    let Some(home) = std::env::var_os("PLAK_ACCEPTANCE_SEED_RUNTIME_HOME") else {
        return;
    };
    let home = PathBuf::from(home);
    std::fs::create_dir_all(&home).unwrap();
    make_private_home(&home);
    drop(
        plakous::sessions::SessionBackend::sqlite(
            plakd::home::paths::PlakPaths::explicit(home.clone()).runtime_database(),
        )
        .expect("create exact current runtime fixture"),
    );
}

#[test]
fn concurrent_real_binaries_refuse_an_incompatible_runtime_without_moving_it() {
    let dir = isolated_home_dir();
    let runtime =
        plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf()).runtime_database();
    install_unsupported_runtime_schema_13(&runtime);
    let before = std::fs::read(&runtime).unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let home = dir.path();

    let outputs = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..2 {
            let barrier = Arc::clone(&barrier);
            workers.push(scope.spawn(move || {
                barrier.wait();
                run_plak(home, &["session", "list"])
            }));
        }
        barrier.wait();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });

    for output in &outputs {
        assert!(!output.status.success());
        assert!(
            stderr(output).contains("was created by an incompatible plakd build"),
            "{}",
            stderr(output)
        );
    }
    assert!(
        !plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf())
            .product_database()
            .exists()
    );
    assert_eq!(std::fs::read(&runtime).unwrap(), before);
}

#[test]
fn another_builds_state_is_named_once_left_untouched_and_its_sessions_refused() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let paths = plakd::home::paths::PlakPaths::explicit(home.to_path_buf());
    // A directory another build keyed, and a pre-key flat state/ member.
    let other = paths.state_root().join("r1.e1.p1.t1");
    let old_session = "0badc0de-0000-4000-8000-000000000001";
    std::fs::create_dir_all(other.join("sessions")).unwrap();
    std::fs::write(
        other.join(format!("sessions/{old_session}.events.jsonl")),
        b"{}\n",
    )
    .unwrap();
    std::fs::write(other.join("product.sqlite3"), b"another build's bytes").unwrap();
    std::fs::write(paths.state_root().join("runtime.sqlite3"), b"flat layout").unwrap();
    let kept = [
        other.join(format!("sessions/{old_session}.events.jsonl")),
        other.join("product.sqlite3"),
        paths.state_root().join("runtime.sqlite3"),
    ];
    let before = kept
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect::<Vec<_>>();

    let listed = run_plak(home, &["session", "list"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let notice = stderr(&listed);
    assert_eq!(
        notice.matches("legacy state entries").count(),
        1,
        "{notice}"
    );
    assert!(notice.contains("2 legacy state entries"), "{notice}");
    // The real binary sizes legacy entries within a wall-clock budget; the
    // byte total and its exhausted form are pinned by the unit tests.
    assert!(
        notice.contains("2 legacy state entries (") && notice.contains(" bytes) remain")
            || notice.contains("2 legacy state entries (size unknown) remain"),
        "{notice}"
    );
    assert!(notice.contains("plakd doctor"), "{notice}");
    assert!(paths.product_database().exists());
    let after = kept
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(after, before);

    let again = run_plak(home, &["session", "list"]);
    assert!(again.status.success(), "{}", stderr(&again));

    let resumed = run_plak(home, &["agent", "--session", old_session]);
    assert!(!resumed.status.success());
    let refusal = format!("{}{}", stdout(&resumed), stderr(&resumed));
    assert!(
        refusal.contains(&format!(
            "session {old_session} was created by an incompatible plakd build (state r1.e1.p1.t1); \
             for offline migration stop the host, use that build's `plakd session export {old_session}`, then use this build's \
             `plakd session import <file>`, or start a new session"
        )),
        "{refusal}"
    );
}

#[test]
fn run_without_login_has_exact_auth_exit() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let _gateway = local_gateway(home);
    let out = run_plak(
        home,
        &[
            "run",
            "--account",
            "grok",
            "--model",
            "grok-4.5",
            "--",
            "hello",
        ],
    );
    assert_eq!(out.status.code(), Some(3), "stderr={}", stderr(&out));
    let err = stderr(&out);
    assert!(
        !err.is_empty() || !stdout(&out).is_empty(),
        "run failure should explain itself"
    );
}

#[test]
fn agent_without_login_has_exact_auth_exit() {
    let dir = isolated_home_dir();
    let home = dir.path();
    let _gateway = local_gateway(home);
    let out = run_plak(
        home,
        &[
            "agent",
            "--account",
            "grok",
            "--model",
            "grok-4.5",
            "--effort",
            "low",
        ],
    );
    assert_eq!(out.status.code(), Some(3), "stderr={}", stderr(&out));
    let err = stderr(&out);
    assert!(
        !err.is_empty() || !stdout(&out).is_empty(),
        "agent failure should explain itself"
    );
}

/// An API account with no key fails as authentication (exit 3) on both
/// faces, before any model is built, and names the command that fixes it.
///
/// One test used to launch all four accounts. Eight process starts crossed
/// the lane's 120s liveness kill under load; the assertions are unchanged.
fn api_account_without_a_key_fails_as_auth(
    account: &str,
    model: &str,
    key_account: &str,
    env: &str,
) {
    let dir = isolated_home_dir();
    let _gateway = local_gateway(dir.path());
    let effort: &[&str] = if account == "openrouter" {
        &[]
    } else {
        &["--effort", "low"]
    };
    let fix = format!("run `plakd key set {key_account}` or set {env}");
    let mut run_args = vec!["run", "--account", account, "--model", model];
    run_args.extend_from_slice(effort);
    run_args.extend_from_slice(&["--", "hello"]);
    let out = run_plak(dir.path(), &run_args);
    assert_eq!(
        out.status.code(),
        Some(3),
        "run {account}: {}",
        stderr(&out)
    );
    let err = stderr(&out);
    assert!(
        err.contains("API key is not set") && err.contains(&fix),
        "run {account}: {err}"
    );
    assert!(!err.contains("[redacted]"), "run {account}: {err}");

    let mut agent_args = vec!["agent", "--account", account, "--model", model];
    agent_args.extend_from_slice(effort);
    let out = run_plak(dir.path(), &agent_args);
    assert_eq!(
        out.status.code(),
        Some(3),
        "agent {account}: {}",
        stderr(&out)
    );
    let lines = stdout(&out);
    assert!(lines.contains(&fix), "agent {account}: {lines}");
    assert!(
        lines.contains(r#""kind":"bye""#),
        "agent {account}: {lines}"
    );
}

#[test]
fn openai_api_account_without_a_key_fails_as_auth_and_names_the_fix() {
    api_account_without_a_key_fails_as_auth("openai", "gpt-6-luna", "openai", "OPENAI_API_KEY");
}

#[test]
fn named_api_import_does_not_use_the_gateways_default_key() {
    use plakous_hosted::binding::{PlatformProvider, TargetSelection};
    use serde_json::{Value, json};
    use std::process::Stdio;

    let dir = isolated_home_dir();
    let home = dir.path();
    let _gateway = local_gateway(home);
    let key = "synthetic-default-key";
    let mut set = local_command(home)
        .args(["key", "set", "openai"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(set.stdin.take().unwrap(), "{key}").unwrap();
    let set = set.wait_with_output().unwrap();
    assert!(set.status.success(), "{}", stderr(&set));
    let mut document: Value =
        serde_json::from_str(include_str!("../fixtures/session-export-v13.json")).unwrap();
    document["workspace_root"] = json!(home);
    document["binding"] = json!({
        "account": "openai/work",
        "model": "gpt-6-luna",
        "effort": "low",
        "composition": "direct",
        "target_selection": TargetSelection::Platform { provider: PlatformProvider::OpenAi }
    });
    let path = home.join("export.json");
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let out = run_plak(home, &["session", "import", path.to_str().unwrap()]);
    let failure = stderr(&out);
    assert_eq!(out.status.code(), Some(3), "{failure}");
    assert!(
        failure.contains("openai/work API key is not set"),
        "{failure}"
    );
    assert!(!failure.contains(key));
    let listed = run_plak(home, &["session", "list"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    assert_eq!(stdout(&listed).trim(), "No sessions in this workspace.");
}

#[test]
fn anthropic_api_account_without_a_key_fails_as_auth_and_names_the_fix() {
    api_account_without_a_key_fails_as_auth(
        "anthropic",
        "claude-sonnet-5",
        "anthropic",
        "ANTHROPIC_API_KEY",
    );
}

#[test]
fn xai_api_account_without_a_key_fails_as_auth_and_names_the_fix() {
    api_account_without_a_key_fails_as_auth("xai-api", "grok-4.6", "xai-api", "XAI_API_KEY");
}

#[test]
fn openrouter_api_account_without_a_key_fails_as_auth_and_names_the_fix() {
    api_account_without_a_key_fails_as_auth(
        "openrouter",
        "vendor/model",
        "openrouter",
        "OPENROUTER_API_KEY",
    );
}

/// No command repairs a non-private home with content: writers refuse with the
/// path and the fix, read-only inspection reports, and the mode is never
/// changed. An empty directory is adopted instead.
#[cfg(unix)]
#[test]
fn a_non_private_home_is_refused_with_its_fix_and_never_repaired() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = isolated_home_dir();
    // An empty directory is adopted (made private) because nothing in it can
    // have been exposed; one with content is refused.
    let fresh = dir.path().join("fresh-home");
    std::fs::create_dir(&fresh).expect("fresh home");
    std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = Command::new(plak_bin())
        .env("PLAK_HOME", &fresh)
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["session", "list"])
        .output()
        .expect("spawn plakd");
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let mode = std::fs::metadata(&fresh)
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "an empty home is adopted");

    let home = dir.path().join("shared-home");
    std::fs::create_dir(&home).expect("home");
    std::fs::write(home.join("config.toml"), "").expect("config");
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let plakd = |args: &[&str]| {
        Command::new(plak_bin())
            .env("PLAK_TEST_STORAGE_CAPACITY", "available")
            .env("PLAK_HOME", &home)
            .env("HOME", dir.path())
            .current_dir(dir.path())
            .args(args)
            .output()
            .expect("spawn plakd")
    };
    let fix = format!("run `chmod 700 {}`", home.display());
    for args in [
        &["session", "list"][..],
        &["config", "set", "skills.enabled", "false"][..],
    ] {
        let out = plakd(args);
        assert_ne!(out.status.code(), Some(0), "{args:?}");
        assert!(stderr(&out).contains(&fix), "{args:?}: {}", stderr(&out));
    }
    for args in [&["status"][..], &["config", "show"][..], &["doctor"][..]] {
        let out = plakd(args);
        if args == ["doctor"] {
            assert!(stdout(&out).contains("chmod 700"), "{}", stdout(&out));
        } else if args == ["status"] {
            assert!(
                stderr(&out).contains("gateway_unavailable:"),
                "{}",
                stderr(&out)
            );
        } else {
            assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
        }
    }
    let mode = std::fs::metadata(&home).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "no command repairs the home");
}

#[test]
fn malformed_argv_has_exact_usage_exit() {
    let dir = isolated_home_dir();
    let out = run_plak(dir.path(), &["definitely-not-a-command"]);
    assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));
}

#[test]
fn the_removed_resume_tree_flag_is_a_parse_error() {
    let dir = isolated_home_dir();
    for args in [
        &["agent", "--resume-tree"][..],
        &["run", "--session", "s", "--resume-tree", "--", "p"][..],
    ] {
        let out = run_plak(dir.path(), args);
        assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));
        let err = stderr(&out);
        assert!(err.contains("unknown option"), "{args:?}: {err}");
    }
}

#[test]
fn agent_openrouter_account_parses_in_help_and_usage() {
    let dir = isolated_home_dir();
    let help = run_plak(dir.path(), &["agent", "--help"]);
    assert!(
        help.status.success(),
        "plakd agent --help failed: {}",
        stderr(&help)
    );
    let text = stdout(&help);
    assert!(
        text.contains("openrouter"),
        "agent help should list openrouter account: {text}"
    );
    let parse = run_plak(
        dir.path(),
        &[
            "agent",
            "--account",
            "openrouter",
            "--model",
            "vendor/model",
            "--help",
        ],
    );
    assert!(
        parse.status.success(),
        "openrouter agent flags must parse before runtime auth: {}",
        stderr(&parse)
    );
}

#[test]
fn state_prune_requires_confirmation_lists_sizes_and_preserves_current_state() {
    let dir = isolated_home_dir();
    let paths = plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf());
    let old = paths.state_root().join("r1.e1.p1.t1");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("retained"), b"1234567").unwrap();
    let flat = paths.state_root().join("pre-key.log");
    std::fs::write(&flat, b"flat state").unwrap();
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    std::fs::write(paths.state_dir().join("current"), b"keep").unwrap();
    let doctor = run_plak(dir.path(), &["doctor"]);
    assert!(stdout(&doctor).contains("7 bytes"), "{}", stdout(&doctor));
    assert!(stdout(&doctor).contains(old.to_str().unwrap()));
    let refused = run_plak(dir.path(), &["state", "prune-legacy"]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("interactive confirmation or explicit --yes"));
    assert!(old.exists());
    let removed = run_plak(dir.path(), &["state", "prune-legacy", "--yes"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!old.exists());
    assert!(!flat.exists());
    assert!(stdout(&removed).contains("pruned 2 non-current state entries"));
    assert!(paths.state_dir().join("current").exists());
    let listed = run_plak(dir.path(), &["session", "list"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    assert!(!stderr(&listed).contains("legacy state"));
}

#[test]
fn state_partial_prune_reports_kept_counts_and_succeeds() {
    let dir = isolated_home_dir();
    let paths = plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf());
    let kept = paths.state_root().join("r1.e1.p1.t1");
    std::fs::create_dir_all(&kept).unwrap();
    let repo = plakous_recursive_subagents::tree::vcs_fixtures::git_repo();
    let db = rusqlite::Connection::open(kept.join("subagents.sqlite3")).unwrap();
    db.execute_batch("PRAGMA user_version=2; CREATE TABLE agent_trees(tree_id TEXT, launch_checkout TEXT); CREATE TABLE agent_workspaces(tree_id TEXT, path TEXT, mode TEXT); CREATE TABLE agent_candidates(tree_id TEXT, candidate_id TEXT, adopted_by TEXT);").unwrap();
    db.execute(
        "INSERT INTO agent_trees VALUES('old', ?1)",
        [repo.path().display().to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO agent_candidates VALUES('old', 'unadopted', NULL)",
        [],
    )
    .unwrap();
    // Schema 2 uses flat candidate refs.
    assert!(
        Command::new("git")
            .args(["update-ref", "refs/plak/candidates/unadopted", "HEAD"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    drop(db);
    let removable = paths.state_root().join("r2.e2.p2.t2");
    std::fs::create_dir(&removable).unwrap();
    let references = paths.home().join("references");
    std::fs::create_dir(&references).unwrap();
    let orphan = references.join(format!("{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&orphan, b"fixture export").unwrap();
    let removed = run_plak(dir.path(), &["state", "prune-legacy", "--yes"]);
    assert_eq!(removed.status.code(), Some(0), "{}", stderr(&removed));
    assert!(stdout(&removed).contains("pruned 1 non-current state entries"));
    assert!(stdout(&removed).contains("kept 1 state entries and 1 owned artifact groups"));
    assert!(stderr(&removed).contains("kept:"));
    assert!(stderr(&removed).contains("1 unadopted refs"));
    assert!(kept.exists());
    assert!(!removable.exists());
    assert!(orphan.exists());
    let removed = run_plak(
        dir.path(),
        &[
            "state",
            "prune-legacy",
            "--yes",
            "--prune-orphaned-references",
        ],
    );
    assert_eq!(removed.status.code(), Some(0), "{}", stderr(&removed));
    assert!(!orphan.exists());
    assert!(kept.exists());
}

#[test]
fn doctor_reports_unowned_home_worktrees_as_informational() {
    let dir = isolated_home_dir();
    let unowned = dir.path().join("worktrees/unowned");
    std::fs::create_dir_all(&unowned).unwrap();
    std::fs::write(unowned.join("work"), b"keep").unwrap();
    let _gateway = local_gateway(dir.path());
    let doctor = run_plak(dir.path(), &["doctor"]);
    assert_eq!(doctor.status.code(), Some(0), "{}", stderr(&doctor));
    let text = stdout(&doctor);
    assert!(text.contains("unowned worktree"), "{text}");
    assert!(text.contains("4 bytes"), "{text}");
    assert!(text.contains("informational; retained"), "{text}");
    let removed = run_plak(dir.path(), &["state", "prune-legacy", "--yes"]);
    assert_eq!(removed.status.code(), Some(0), "{}", stderr(&removed));
    assert!(unowned.exists());
}

#[test]
fn prune_keeps_orphaned_references_unless_explicitly_requested() {
    let dir = isolated_home_dir();
    let paths = plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf());
    let old = paths.state_root().join("r1.e1.p1.t1");
    std::fs::create_dir_all(&old).unwrap();
    let references = paths.home().join("references");
    std::fs::create_dir(&references).unwrap();
    let orphan = references.join(format!("{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&orphan, b"fixture export").unwrap();
    let removed = run_plak(dir.path(), &["state", "prune-legacy", "--yes"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!old.exists());
    assert!(
        orphan.exists(),
        "an orphaned reference can be the only surviving export"
    );
    let removed = run_plak(
        dir.path(),
        &[
            "state",
            "prune-legacy",
            "--yes",
            "--prune-orphaned-references",
        ],
    );
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!orphan.exists());
}

#[test]
fn rejected_exports_do_not_create_state_or_reference_files() {
    for version in [6, 7, 8, 10] {
        let dir = isolated_home_dir();
        let path = dir.path().join("export.json");
        let source = match version {
            7 => include_str!("../fixtures/session-export-v7.json"),
            10 => include_str!("../fixtures/session-export-v10.json"),
            _ => include_str!("../fixtures/session-export-v8.json"),
        };
        let mut doc: serde_json::Value = serde_json::from_str(source).unwrap();
        doc["version"] = serde_json::json!(version);
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let rejected = run_plak(dir.path(), &["session", "import", path.to_str().unwrap()]);
        assert!(!rejected.status.success());
        assert!(
            stderr(&rejected).contains(&format!("version {version}")),
            "{}",
            stderr(&rejected)
        );
        assert!(
            !plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf())
                .state_root()
                .exists()
        );
        assert!(!dir.path().join("references").exists());
    }
}

#[test]
fn malformed_v13_history_refuses_before_any_state_admission() {
    let dir = isolated_home_dir();
    let path = dir.path().join("v13.json");
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/session-export-v13.json")).unwrap();
    doc["history"] = serde_json::json!({"replay_account":"00ff","replay_model":"carry.model","groups":[{"kind":"conversation","messages":[{"id":"not-a-uuid","actor":"user","origin":"user_input","blocks":[{"kind":"text","text":"hello","phase":null}]}]}]});
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let rejected = run_plak(dir.path(), &["session", "import", path.to_str().unwrap()]);
    assert!(!rejected.status.success());
    assert!(
        stderr(&rejected).contains("invalid carried history"),
        "{}",
        stderr(&rejected)
    );
    assert!(
        !plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf())
            .state_root()
            .exists()
    );
}

#[test]
fn unreadable_legacy_entry_is_best_effort_for_session_list_and_doctor() {
    use std::os::unix::fs::PermissionsExt as _;
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = isolated_home_dir();
    let paths = plakd::home::paths::PlakPaths::explicit(dir.path().to_path_buf());
    let old = paths.state_root().join("r1.e1.p1.t1");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("secret-size"), b"retained").unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o000)).unwrap();
    let listed = run_plak(dir.path(), &["session", "list"]);
    let doctor = run_plak(dir.path(), &["doctor"]);
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(listed.status.success(), "{}", stderr(&listed));
    assert!(
        stderr(&listed).contains("size unknown"),
        "{}",
        stderr(&listed)
    );
    let report = stdout(&doctor);
    assert!(report.contains(old.to_str().unwrap()), "{report}");
    assert!(report.contains("WARNING · size unavailable:"), "{report}");
    assert!(report.contains("Result:"), "{report}");
    assert!(!stderr(&doctor).contains("could not inspect"));
}

/// The repository-only MCP fixture server, selected from Cargo's artifact records.
fn fake_mcp_server() -> PathBuf {
    let server =
        PathBuf::from(std::env::var_os("PLAK_MCP_SERVER").expect("PLAK_MCP_SERVER fixture"));
    assert!(
        server.is_file(),
        "{} is missing; run the workspace tests so the fixture binary is built",
        server.display()
    );
    server
}

/// One HTTP/1.1 GET standing in for the browser; returns the `Location` the
/// authorization server redirects to.
fn browse_to_redirect(url: &str) -> String {
    let rest = url.strip_prefix("http://").expect("loopback http url");
    let (authority, target) = rest.split_at(rest.find('/').expect("url path"));
    let mut stream = std::net::TcpStream::connect(authority).expect("connect");
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .expect("request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("response");
    response
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("location")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_else(|| panic!("no redirect in:\n{response}"))
}

/// Runs `plakd mcp login fake --remote`, plays the browser on the authorize
/// URL it prints and pastes back the redirect; returns the stderr after the
/// URL.
fn login_by_paste_back(home: &std::path::Path) -> String {
    use std::io::BufRead as _;

    let mut login = Command::new(plak_bin())
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY")
        .current_dir(home)
        .args(["mcp", "login", "fake", "--remote"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = login.stdin.take().unwrap();
    let mut stderr = std::io::BufReader::new(login.stderr.take().unwrap());
    let mut shown = String::new();
    let authorize = loop {
        let mut line = String::new();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "no authorization URL in:\n{shown}"
        );
        shown.push_str(&line);
        if line.starts_with("http://") && line.contains("/authorize?") {
            break line.trim().to_owned();
        }
    };
    assert!(shown.contains("mcp server fake: authorization server http://127.0.0.1"));
    assert!(
        authorize.contains("code_challenge_method=S256"),
        "{authorize}"
    );
    let redirect = browse_to_redirect(&authorize);
    writeln!(stdin, "{redirect}").unwrap();
    drop(stdin);
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    let status = login.wait().unwrap();
    assert!(status.success(), "stderr:\n{shown}{rest}");
    rest
}

/// `plakd mcp login --remote` against a scripted OAuth server: the pasted
/// callback URL completes the login, `list` reports it, and `logout`
/// revokes it. A login over SSH without `--remote`, and one for a server
/// without `auth = "oauth"`, are refused before anything is contacted.
#[test]
fn mcp_login_remote_paste_back_logs_in_and_logout_revokes() {
    use std::io::BufRead as _;

    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let mut server = Command::new(fake_mcp_server())
        .args(["--http", "--oauth"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the fixture server");
    let mut line = String::new();
    std::io::BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let url = line
        .trim()
        .strip_prefix("listening on ")
        .expect("fixture url")
        .to_owned();
    let ok = |output: &std::process::Output| {
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    ok(&run_plak(
        home,
        &["mcp", "add", "fake", "--url", &url, "--oauth"],
    ));
    ok(&run_plak(home, &["mcp", "add", "plain", "--url", &url]));
    assert!(ok(&run_plak(home, &["mcp", "list"])).contains("not logged in"));
    assert!(
        ok(&run_plak(home, &["mcp", "logout", "fake"]))
            .contains("mcp server fake is not logged in; nothing to log out")
    );

    let refused = run_plak(home, &["mcp", "login", "plain", "--remote"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("mcp server plain does not use oauth"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let mut ssh = Command::new(plak_bin());
    let ssh = ssh
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .env("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22")
        .current_dir(home)
        .args(["mcp", "login", "fake"])
        .output()
        .unwrap();
    assert!(!ssh.status.success());
    assert!(
        String::from_utf8_lossy(&ssh.stderr).contains("plakd mcp login fake --remote"),
        "{}",
        String::from_utf8_lossy(&ssh.stderr)
    );

    let rest = login_by_paste_back(home);
    assert!(rest.contains("mcp server fake: logged in"), "{rest}");
    assert!(
        home.join("secrets/mcp-oauth/fake/credential.json")
            .is_file()
    );
    let listed = ok(&run_plak(home, &["mcp", "list"]));
    assert!(listed.contains("login: logged in"), "{listed}");

    assert!(
        ok(&run_plak(home, &["mcp", "logout", "fake"]))
            .contains("logged out of mcp server fake; the authorization server revoked the grant")
    );
    assert!(ok(&run_plak(home, &["mcp", "list"])).contains("not logged in"));
    login_by_paste_back(home);
    let failed = Command::new(plak_bin())
        .env("PLAK_HOME", home)
        .env("HOME", home)
        .env(
            "PLAK_TEST_FAULTS",
            "host=127.0.0.1,path=/revoke,nth=1,fault=503",
        )
        .current_dir(home)
        .args(["mcp", "logout", "fake"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        error.contains("the login is quarantined and was not retired"),
        "{error}"
    );
    assert_eq!(error.matches("not retired").count(), 1, "{error}");
    assert!(!error.contains("may be quarantined"), "{error}");
    let shown = ok(&run_plak(home, &["mcp", "show", "fake"]));
    assert!(shown.contains("quarantined"), "{shown}");
    assert!(!shown.contains("a refresh outcome is unknown"), "{shown}");
    assert!(shown.contains("refresh or revocation"), "{shown}");
    ok(&run_plak(home, &["mcp", "logout", "fake", "--local"]));
    server.kill().unwrap();
    server.wait().unwrap();
}

/// `plakd mcp prompts` lists a server's prompts and prints one expansion as
/// the single user message an invocation sends: the untrusted banner, then
/// each server message under its role label, the assistant one included.
#[test]
fn mcp_prompts_list_and_expand_into_one_labelled_user_message() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let server = fake_mcp_server();
    let ok = |output: std::process::Output| {
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    ok(run_plak(
        home,
        &["mcp", "add", "fake", "--", server.to_str().unwrap()],
    ));
    let listed = ok(run_plak(home, &["mcp", "prompts", "fake"]));
    assert!(
        listed.starts_with("mcp server fake: 3 prompts\n"),
        "{listed}"
    );
    assert!(
        listed.contains(
            "  review: Reviews a target.\n    --arg target=… (required)\n    --arg focus=…\n"
        ),
        "{listed}"
    );
    let expanded = ok(run_plak(
        home,
        &[
            "mcp",
            "prompts",
            "fake",
            "review",
            "--arg",
            "target=main",
            "--arg",
            "focus=tests",
        ],
    ));
    assert_eq!(
        expanded,
        "[prompt mcp:fake/review requested by the user; its content comes from an untrusted server]\n\
         user:\nReview main.\nassistant:\nI will focus on tests.\nuser:\n[image 1]\n\
         (1 image attached, not shown here)\n"
    );
    let refused = run_plak(home, &["mcp", "prompts", "fake", "review"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("argument target is required"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[test]
fn installed_binary_manifest_preserves_version_and_help_identity() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let root = tempfile::tempdir().unwrap();
    let staged = root.path().join("staging");
    std::fs::create_dir(&staged).unwrap();
    let executable = staged.join("plakd");
    std::fs::copy(plak_bin(), &executable).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o555)).unwrap();
    let expected = format!("plakd {}\n", expected_version_label());
    let run = |path: &std::path::Path, args: &[&str]| {
        Command::new(path)
            .args(args)
            .env("HOME", root.path())
            .env("PLAK_HOME", root.path().join("home"))
            .output()
            .unwrap()
    };
    let missing = run(&executable, &["version"]);
    assert_eq!(stdout(&missing), expected);
    let probe = Command::new(&executable)
        .env("HOME", root.path())
        .env("PLAK_HOME", root.path().join("probe-home"))
        .args([
            "version",
            "--write-binary-manifest",
            staged.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    assert_eq!(probe.stdout, [] as [u8; 0]);
    let manifest = std::fs::read_to_string(staged.join("binary-id")).unwrap();
    let words: Vec<_> = manifest.split_whitespace().collect();
    let metadata = std::fs::metadata(&executable).unwrap();
    assert_eq!(words.len(), 5);
    assert_eq!(words[1], metadata.dev().to_string());
    assert_eq!(words[2], metadata.ino().to_string());
    assert_eq!(words[3], metadata.len().to_string());
    assert_eq!(
        words[4],
        (i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()))
            .to_string()
    );
    assert!(expected.contains(words[0]));
    assert_eq!(
        std::fs::metadata(staged.join("binary-id"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    let snapshot = root
        .path()
        .join(".local/lib/plak/release")
        .join("a".repeat(64));
    std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    std::fs::rename(staged, &snapshot).unwrap();
    let installed = snapshot.join("plakd");
    for arguments in [&["version"][..], &["--version"][..]] {
        assert_eq!(stdout(&run(&installed, arguments)), expected);
    }
    assert!(stdout(&run(&installed, &["--help"])).contains(&expected_version_label()));
    let manifest_path = snapshot.join("binary-id");
    let mut fields: Vec<_> = manifest.split_whitespace().map(str::to_owned).collect();
    let forged = if fields[0] == "abcdef012345" {
        "012345abcdef"
    } else {
        "abcdef012345"
    };
    fields[0] = forged.to_owned();
    std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&manifest_path, fields.join(" ")).unwrap();
    let links = root.path().join(".local/bin");
    std::fs::create_dir_all(&links).unwrap();
    let link = links.join("plakd");
    std::os::unix::fs::symlink(&installed, &link).unwrap();
    let from_link = || {
        Command::new(&link)
            .arg("version")
            .current_dir(root.path().parent().unwrap())
            .env("HOME", root.path())
            .env("PLAK_HOME", root.path().join("home"))
            .output()
            .unwrap()
    };
    assert!(stdout(&from_link()).contains(&format!("binary {forged}")));
    fields[3] = "0".to_owned();
    std::fs::write(&manifest_path, fields.join(" ")).unwrap();
    assert_eq!(stdout(&from_link()), expected);
    assert!(!root.path().join("probe-home").exists());
}
