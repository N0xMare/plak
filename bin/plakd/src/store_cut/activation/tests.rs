use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::*;

fn sandbox() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    let mut builder = tempfile::Builder::new();
    builder.permissions(fs::Permissions::from_mode(0o700));
    std::env::var_os("PLAK_TEST_TMPDIR")
        .filter(|path| !path.is_empty())
        .map_or_else(|| builder.tempdir(), |path| builder.tempdir_in(path))
        .unwrap()
}

fn fixture(root: &Path) -> (PlakPaths, PathBuf, String) {
    fixture_with_rollback_copy(root, None)
}

fn fixture_with_rollback_copy(
    root: &Path,
    rollback_copy: Option<&str>,
) -> (PlakPaths, PathBuf, String) {
    let paths = PlakPaths::explicit(root.join("home"));
    paths.ensure_layout().unwrap();
    let cut = Cut::at(&paths);
    fs::remove_dir(cut.native.join("sessions")).unwrap();
    fs::remove_dir(&cut.native).unwrap();
    fs::create_dir(&cut.source).unwrap();
    if let Some(name) = rollback_copy {
        record(&cut.source.join(name), b"historical bytes").unwrap();
    }
    for cohort in super::super::COHORTS {
        drop(super::super::tests::legacy(&cut.source, cohort));
    }
    drop(plakous::sessions::SessionBackend::sqlite(cut.source.join(FILES[0])).unwrap());
    let staged = root.join("candidate");
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700).create(&staged).unwrap();
    let mut source_cut = std::collections::BTreeMap::new();
    for name in FILES {
        source_cut.insert(
            name,
            super::super::source_cut(&rusqlite::Connection::open(cut.source.join(name)).unwrap())
                .unwrap(),
        );
    }
    fs::copy(cut.source.join(FILES[0]), staged.join(FILES[0])).unwrap();
    super::super::transform(&cut.source, &staged.join(FILES[1])).unwrap();
    let image = |name| {
        let bytes = fs::read(staged.join(name)).unwrap();
        serde_json::json!({"name": name, "bytes": bytes.len(), "sha256": artifact::hex_digest(&Sha256::digest(bytes))})
    };
    let envelope = artifact::canonical(&serde_json::json!({
        "version": 1, "source_key": SOURCE_KEY, "source_revision": SOURCE_REVISION,
        "destination_key": crate::home::state::state_key(),
        "destination_fingerprint": crate::orchestration::store::schema::SCHEMA.base_fingerprint,
        "runtime": image(FILES[0]), "product": image(FILES[1]), "source_cut": source_cut,
        "retained_source_rollback_copies": super::super::artifacts::validate_source_entries(&cut.source).unwrap(),
        "artifact_inventory": super::super::artifacts::inventory(&cut.source).unwrap(),
    }))
    .unwrap();
    record(&staged.join("transfer.json"), &envelope).unwrap();
    (
        paths,
        staged,
        artifact::hex_digest(&Sha256::digest(envelope)),
    )
}

#[test]
fn predecessor_rollback_files_are_inventoried_but_stay_with_the_source() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let root = sandbox();
    let (paths, staged, _) = fixture(root.path());
    let cut = Cut::at(&paths);
    let names = [
        "product.pre-revision-39.sqlite3",
        "product.pre-revision-40.sqlite3",
        "runtime.pre-codec-bootstrap.sqlite3",
        "runtime.pre-codec-bootstrap.sqlite3-shm",
        "runtime.pre-codec-bootstrap.sqlite3-wal",
        "subagents.pre-revision-11.sqlite3",
        "subagents.pre-revision-12.sqlite3",
    ];
    let artifacts = super::super::artifacts::validate_source_entries;
    for name in names {
        record(&cut.source.join(name), b"historical bytes").unwrap();
    }
    assert_eq!(artifacts(&cut.source).unwrap(), names);
    assert_eq!(
        super::super::artifacts::copy(&cut.source, &staged).unwrap(),
        super::super::artifacts::verify_candidate(&staged).unwrap()
    );
    for name in names {
        assert!(!staged.join(name).exists());
        assert_eq!(
            fs::read(cut.source.join(name)).unwrap(),
            b"historical bytes"
        );
    }
    let unknown = cut.source.join("product.pre-revision-41.sqlite3");
    record(&unknown, b"unknown").unwrap();
    assert!(artifacts(&cut.source).is_err());
    fs::remove_file(unknown).unwrap();
    let path = cut.source.join(names[0]);
    let alias = root.path().join("hard-link");
    fs::hard_link(&path, &alias).unwrap();
    assert!(artifacts(&cut.source).is_err());
    fs::remove_file(alias).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(artifacts(&cut.source).is_err());
    fs::remove_file(&path).unwrap();
    symlink(cut.source.join(names[1]), path).unwrap();
    assert!(artifacts(&cut.source).is_err());
}

fn refuse_changed_rollback_inventory(staged_with_copy: bool) {
    let root = sandbox();
    let name = "product.pre-revision-39.sqlite3";
    let (paths, staged, approved) =
        fixture_with_rollback_copy(root.path(), staged_with_copy.then_some(name));
    let cut = Cut::at(&paths);
    let copy = cut.source.join(name);
    if staged_with_copy {
        fs::remove_file(&copy).unwrap();
    } else {
        record(&copy, b"historical bytes").unwrap();
    }
    let failure = promote(&paths, &staged, &approved, &mut io::sink()).unwrap_err();
    assert!(
        failure
            .message()
            .contains("source rollback copies changed after staging")
    );
    assert!(cut.status().unwrap() == Phase::NotPromoted);
    assert!(cut.source.is_dir() && staged.is_dir() && !cut.native.exists());
}

#[test]
fn promotion_refuses_a_rollback_copy_added_after_staging() {
    refuse_changed_rollback_inventory(false);
}

#[test]
fn promotion_refuses_a_rollback_copy_removed_after_staging() {
    refuse_changed_rollback_inventory(true);
}

#[test]
fn rollback_rejects_write_admission_unless_discard_is_explicit() {
    let root = sandbox();
    let (paths, staged, approved) = fixture(root.path());
    let cut = Cut::at(&paths);
    promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
    let intent: Intent = read_json(&cut.record(INTENT)).unwrap();
    assert!(admits_native(&paths).unwrap());
    drop(crate::writers::exclusive_writer(&paths).unwrap());
    assert!(rollback(&paths, false, &mut io::sink()).is_err());
    rollback(&paths, true, &mut io::sink()).unwrap();
    check_image(&cut.source, &intent.source_sha256).unwrap();
    assert!(cut.status().unwrap() == Phase::RolledBack);
    assert!(!admits_native(&paths).unwrap());
}

#[test]
fn promotion_cannot_exchange_a_source_reopened_after_candidate_publication() {
    let root = sandbox();
    let (paths, staged, approved) = fixture(root.path());
    let cut = Cut::at(&paths);
    let writer = std::cell::OnceCell::new();
    let result = promote_with(&paths, &staged, &approved, &mut io::sink(), |at| {
        if at == "candidate-published" {
            let connection = rusqlite::Connection::open(cut.source.join(FILES[1])).unwrap();
            connection
                .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
                .unwrap();
            assert!(writer.set(connection).is_ok());
        }
    });
    assert!(writer.get().is_some());
    assert!(
        result
            .unwrap_err()
            .message()
            .contains("in use or unreadable")
    );
    assert!(cut.status().unwrap() == Phase::PromotionPrepared);
    assert!(!admits_native(&paths).unwrap());
    abort(&paths, &mut io::sink()).unwrap();
    drop(writer);
    assert!(cut.source.is_dir());
    assert!(!cut.native.exists());
    assert!(cut.record(ABORTED_CANDIDATE).is_dir());
    assert!(cut.status().unwrap() == Phase::Aborted);
}

#[test]
fn abort_preserves_a_source_changed_after_preparation() {
    let root = sandbox();
    let (paths, staged, approved) = fixture(root.path());
    let cut = Cut::at(&paths);
    let path = cut.source.join("sessions");
    let result = promote_with(&paths, &staged, &approved, &mut io::sink(), |at| {
        if at == "candidate-published" {
            fs::create_dir(&path).unwrap();
        }
    });
    assert!(
        result
            .unwrap_err()
            .message()
            .contains("state image differs")
    );
    assert!(cut.status().unwrap() == Phase::PromotionPrepared);
    abort(&paths, &mut io::sink()).unwrap();
    assert!(path.is_dir());
    assert!(!admits_native(&paths).unwrap());
}

#[test]
fn zero_length_native_sidecars_do_not_require_discard() {
    let root = sandbox();
    let (paths, staged, approved) = fixture(root.path());
    let cut = Cut::at(&paths);
    promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
    for name in ["product.sqlite3-wal", "product.sqlite3-shm"] {
        record(&cut.native.join(name), b"").unwrap();
    }
    rollback(&paths, false, &mut io::sink()).unwrap();
    assert!(cut.status().unwrap() == Phase::RolledBack);
}

#[test]
fn committed_product_wal_requires_explicit_discard_even_without_write_admission() {
    use rusqlite::config::DbConfig;

    let root = sandbox();
    let (paths, staged, approved) = fixture(root.path());
    let cut = Cut::at(&paths);
    promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
    let product = cut.native.join(FILES[1]);
    let before = fs::read(&product).unwrap();
    let database = rusqlite::Connection::open(&product).unwrap();
    database
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    database
        .execute_batch("CREATE TABLE committed_product_write (value TEXT);")
        .unwrap();
    drop(database);
    assert_eq!(fs::read(&product).unwrap(), before);
    assert!(
        fs::metadata(cut.native.join("product.sqlite3-wal"))
            .unwrap()
            .len()
            > 0
    );
    assert!(!cut.record(USED).exists());

    let error = rollback(&paths, false, &mut io::sink()).unwrap_err();
    assert!(error.message().contains("changed bytes"));
    assert!(!cut.record(INVERSE).exists());
    assert!(cut.status().unwrap() == Phase::Promoted);
    rollback(&paths, true, &mut io::sink()).unwrap();
    assert!(cut.status().unwrap() == Phase::RolledBack);
}

#[test]
fn discard_refuses_changed_runtime_history() {
    // Change each signal independently. The second synthetic edit leaves
    // the feed tail alone, so receipt evidence is what prevents discard.
    for change in [
        "INSERT INTO sessions VALUES(
             '00000000-0000-0000-0000-000000000001',
             '00000000-0000-0000-0000-000000000002',
             zeroblob(8),zeroblob(8),0,1,0,1,1,0)",
        "PRAGMA foreign_keys=OFF;
         INSERT INTO commit_receipts VALUES(
             'checkpoint','session','branch','owner',zeroblob(8),zeroblob(56),0,
             zeroblob(8),zeroblob(8),'parent',zeroblob(8),zeroblob(32),1)",
    ] {
        let root = sandbox();
        let (paths, staged, approved) = fixture(root.path());
        let cut = Cut::at(&paths);
        promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
        let database = rusqlite::Connection::open(cut.native.join(FILES[0])).unwrap();
        database.execute_batch(change).unwrap();
        drop(database);
        let error = rollback(&paths, true, &mut io::sink()).unwrap_err();
        assert!(error.message().contains("fix forward"));
        assert!(cut.status().unwrap() == Phase::Promoted);
        assert!(!cut.record(INVERSE).exists());
    }
}

#[test]
fn cut_interruptions_are_resumable_at_every_publication_boundary() {
    const FILTER: &str = "store_cut::activation::tests::cut_interruptions_are_resumable_at_every_publication_boundary";
    const ROOT: &str = "PLAK_CUT_EXCHANGE_TEST_HOME";
    const AT: &str = "PLAK_CUT_EXCHANGE_TEST_BOUNDARY";
    const APPROVAL: &str = "PLAK_CUT_EXCHANGE_TEST_APPROVAL";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let paths = PlakPaths::explicit(root.join("home"));
        let at = std::env::var(AT).unwrap();
        let approval = std::env::var(APPROVAL).unwrap();
        let boundary = |name: &str| {
            if name == at {
                rustix::process::kill_process(
                    rustix::process::getpid(),
                    rustix::process::Signal::KILL,
                )
                .unwrap();
            }
        };
        if at.starts_with("abort") {
            abort_with(&paths, &mut io::sink(), boundary).unwrap();
        } else if at.starts_with("retire") {
            retire_with(&paths, true, &mut io::sink(), boundary).unwrap();
        } else if at.starts_with("rollback") {
            rollback_with(&paths, false, &mut io::sink(), boundary).unwrap();
        } else {
            promote_with(
                &paths,
                &root.join("candidate"),
                &approval,
                &mut io::sink(),
                boundary,
            )
            .unwrap();
        }
        panic!("crash boundary was not reached");
    }
    for at in [
        "promotion-intent",
        "promotion-prepared",
        "candidate-published",
        "promotion-exchanged",
        "promotion-receipt",
        "promotion-complete",
        "rollback-intent",
        "rollback-prepared",
        "rollback-exchanged",
        "rollback-receipt",
        "rollback-complete",
        "abort-prepared",
        "abort-moved",
        "retire-prepared",
        "retire-removed",
    ] {
        let root = sandbox();
        let (paths, staged, approved) = fixture(root.path());
        let cut = Cut::at(&paths);
        let inverse = at.starts_with("rollback");
        let retiring = at.starts_with("retire");
        let aborting = at.starts_with("abort");
        if inverse || retiring {
            promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
        } else if aborting {
            // Refuse just before exchange, leaving the staged candidate in
            // the native path and the original directory untouched.
            assert!(
                promote_with(&paths, &staged, &approved, &mut io::sink(), |at| {
                    if at == "candidate-published" {
                        fs::create_dir(cut.source.join("sessions")).unwrap();
                    }
                })
                .is_err()
            );
        }
        let exit = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", FILTER])
            .env(ROOT, root.path())
            .env(AT, at)
            .env(APPROVAL, &approved)
            .status()
            .unwrap();
        assert_eq!(exit.signal(), Some(9), "{at}");
        if aborting {
            assert!(!admits_native(&paths).unwrap());
            abort(&paths, &mut io::sink()).unwrap();
            assert!(cut.status().unwrap() == Phase::Aborted);
            assert!(cut.source.is_dir());
            assert!(cut.record(ABORTED_CANDIDATE).is_dir());
            continue;
        }
        if retiring {
            assert!(admits_native(&paths).unwrap());
            assert!(rollback(&paths, true, &mut io::sink()).is_err());
            if at == "retire-prepared" {
                fs::remove_file(cut.retained.join(FILES[0])).unwrap();
            }
            retire(&paths, true, &mut io::sink()).unwrap();
            assert!(cut.status().unwrap() == Phase::Retired);
            assert!(admits_native(&paths).unwrap());
            assert!(!cut.retained.exists());
            continue;
        }
        assert_ne!(cut.source.is_dir(), cut.retained.is_dir(), "{at}");
        if inverse {
            rollback(&paths, false, &mut io::sink()).unwrap();
        } else {
            promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
            assert!(admits_native(&paths).unwrap());
            rollback(&paths, false, &mut io::sink()).unwrap();
        }
        let intent: Intent = read_json(&cut.record(INTENT)).unwrap();
        check_image(&cut.source, &intent.source_sha256).unwrap();
        assert!(cut.status().unwrap() == Phase::RolledBack);
    }
}

#[test]
fn pinned_predecessor_cannot_start_or_create_state_after_promotion() {
    let old = pinned_predecessor();
    let root = sandbox();
    let (paths, staged, approved) = fixture(root.path());
    let cut = Cut::at(&paths);
    let command = || {
        let mut command = Command::new(&old);
        command
            .env_clear()
            .env("PLAK_HOME", paths.home())
            .env("XDG_STATE_HOME", root.path().join("xdg"))
            .current_dir(root.path())
            .stdin(Stdio::null());
        command
    };
    let run = |args: &[&str]| {
        let mut child = command()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(10) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("predecessor did not refuse promptly");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    };
    let info = run(&["version", "--build-info"]);
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(info["revision"], SOURCE_REVISION);
    assert_eq!(info["state_key"], SOURCE_KEY);
    // The stopped predecessor home has already opened its diagnostic log.
    record(&paths.home().join("logs/plak.log"), b"").unwrap();
    let socket = root.path().join("gateway.sock");
    record(
        &paths.home().join("gateway.toml"),
        format!("socket = {:?}\n", socket.to_str().unwrap()).as_bytes(),
    )
    .unwrap();
    record(
        &paths.home().join("config.toml"),
        format!("[gateway]\naddress = \"unix:{}\"\n", socket.display()).as_bytes(),
    )
    .unwrap();
    let mut gateway = Gateway(
        command()
            .args(["gateway", "serve"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(
            gateway.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(10)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    promote(&paths, &staged, &approved, &mut io::sink()).unwrap();
    let before = image_digest(&paths.state_root(), false).unwrap();
    let names = inventory_names(root.path());
    for args in [
        &["host"][..],
        &[
            "session",
            "rename",
            "00000000-0000-4000-8000-000000000001",
            "blocked",
        ][..],
    ] {
        let output = run(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr.to_ascii_lowercase().contains("not a directory"),
            "{args:?}: {stderr}"
        );
        assert_eq!(image_digest(&paths.state_root(), false).unwrap(), before);
        assert_eq!(inventory_names(root.path()), names);
        eprintln!("predecessor {args:?} refused without changing state: {stderr}");
    }
    let before = candidate_digest(&cut.native, false, true).unwrap();
    let backup = root.path().join("predecessor-backup");
    for args in [
        &["state", "prune-legacy", "--yes"][..],
        &["store", "backup", backup.to_str().unwrap(), "--stopped"][..],
        &["doctor"][..],
    ] {
        let output = run(args);
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(
            candidate_digest(&cut.native, false, true).unwrap(),
            before,
            "{args:?} changed candidate"
        );
        assert!(is_stub(&cut.source).unwrap(), "{args:?} removed the fence");
        assert!(!backup.exists());
        eprintln!(
            "predecessor {args:?} left durable candidate state unchanged ({})",
            output.status
        );
    }
    rollback(&paths, false, &mut io::sink()).unwrap();
}

fn pinned_predecessor() -> PathBuf {
    let directory = std::env::var_os("PLAK_STORE_CUT_SOURCE")
        .expect("prepare the pinned cut source with tools/gate/build_predecessor.py --store-cut");
    PathBuf::from(directory).join("plakd")
}

fn inventory_names(path: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort_unstable();
    let mut names = Vec::new();
    for entry in entries {
        if entry.is_dir() {
            names.extend(inventory_names(&entry));
        }
        names.push(entry);
    }
    names
}

#[test]
fn pinned_predecessor_backup_reopens_through_the_cut_and_rollback() {
    let binary = pinned_predecessor();
    let root = sandbox();
    let paths = PlakPaths::explicit(root.path().join("home"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(paths.home())
        .unwrap();
    let socket = root.path().join("g.sock");
    let script = root.path().join("script.json");
    record(
        &script,
        br#"{"version":1,"repeat_last_step":true,"steps":[{"output":{"text":"settled synthetic reply"}}]}"#,
    )
    .unwrap();
    record(
        &paths.home().join("gateway.toml"),
        format!("socket = {:?}\n", socket.to_str().unwrap()).as_bytes(),
    )
    .unwrap();
    record(
        &paths.home().join("config.toml"),
        format!("[gateway]\naddress = \"unix:{}\"\n", socket.display()).as_bytes(),
    )
    .unwrap();
    let command = || {
        let mut command = Command::new(&binary);
        command
            .env_clear()
            .env("HOME", root.path().join("fake-home"))
            .env("XDG_STATE_HOME", root.path().join("xdg"))
            .env("PLAK_HOME", paths.home())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", "/tmp")
            .env("PLAK_TEST_MODEL", "offline-loopback-v1")
            .env("PLAK_TEST_SCRIPT", &script)
            .env("PLAK_TEST_EVIDENCE", root.path().join("offline.jsonl"))
            .env("PLAK_TEST_RUNNER_DETACHED", "1")
            .current_dir(root.path())
            .stdin(Stdio::null());
        command
    };
    let run = |args: &[&str]| {
        let output = command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let info: serde_json::Value =
        serde_json::from_slice(&run(&["version", "--build-info"])).unwrap();
    assert_eq!(info["revision"], SOURCE_REVISION);
    assert_eq!(info["state_key"], SOURCE_KEY);
    assert_eq!(info["test_hooks"], true);
    let mut gateway = Gateway(
        command()
            .args(["gateway", "serve"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(gateway.0.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let sessions =
        std::env::var("PLAK_CUT_REHEARSAL_ROOTS").map_or(2, |value| value.parse::<i64>().unwrap());
    assert!((2..=16_384).contains(&sessions));
    for i in 0..sessions {
        let prompt = format!("synthetic cut prompt {i}");
        let result = run(&[
            "run",
            "--account",
            "codex",
            "--model",
            "offline-loopback-v1",
            "--timeout",
            "15",
            "--",
            &prompt,
        ]);
        assert!(
            String::from_utf8(result)
                .unwrap()
                .contains("settled synthetic reply")
        );
    }
    let cut = Cut::at(&paths);
    let old = rusqlite::Connection::open(cut.source.join(FILES[1])).unwrap();
    let id: String = old
        .query_row("SELECT id FROM sessions ORDER BY id LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    drop(old);
    run(&["session", "archive", &id, "--yes"]);
    fs::write(
        &script,
        artifact::canonical(&serde_json::json!({
            "version": 1, "process_tools": true,
            "steps": [
                {"output": {"tool": {"name": "process_session_start", "arguments": {
                    "command": "printf 'cut retained output\\n'; read input",
                    "workdir": ".", "login": false, "tty": false, "keep_stdin_open": true,
                    "yield_time_ms": 250, "max_output_bytes": 8192
                }}}, "finish": "tool_calls"},
                {"output": {"tool": {"name": "process_session_terminate", "arguments": {
                    "session_id": "$session_id"
                }}}, "finish": "tool_calls"},
                {"output": {"text": "synthetic job settled"}}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let job_result = run(&[
        "run",
        "--account",
        "codex",
        "--model",
        "offline-loopback-v1",
        "--timeout",
        "15",
        "--",
        "synthetic job prompt",
    ]);
    assert!(
        std::str::from_utf8(&job_result)
            .unwrap()
            .contains("synthetic job settled")
    );
    let jobs = cut.source.join("jobs");
    let outputs = inventory_names(&jobs)
        .into_iter()
        .filter(|entry| entry.extension().is_some_and(|ext| ext == "log"))
        .collect::<Vec<_>>();
    assert_eq!(outputs.len(), 1);
    let output = outputs[0].strip_prefix(&jobs).unwrap();
    let output_path = Path::new("jobs").join(output);
    let output_bytes = fs::read(cut.source.join(&output_path)).unwrap();
    assert_eq!(output_bytes, b"cut retained output\n");
    let child_script = root.path().join("child.json");
    record(
        &child_script,
        br#"{"version":1,"repeat_last_step":true,"steps":[{"output":{"text":"synthetic child reply"}}]}"#,
    )
    .unwrap();
    fs::write(
        &script,
        artifact::canonical(&serde_json::json!({
            "version": 1, "tree": true, "durable_tree": true,
            "repeat_last_step": true, "product_child_script": child_script,
            "steps": [
                {"output": {"tool": {"name": "spawn_agent", "arguments": {
                    "template": "review", "tier": "read_only", "description": "synthetic reviewer",
                    "prompt": "check synthetic history",
                    "output_schema_json": "{\"type\":\"object\",\"properties\":{\"summary\":{\"type\":\"string\"}},\"required\":[\"summary\"],\"additionalProperties\":false}"
                }}}, "finish": "tool_calls"},
                {"output": {"tool": {"name": "wait_agent", "arguments": {
                    "agent_ids": ["$result.agent_id"]
                }}}, "finish": "tool_calls"},
                {"output": {"text": "synthetic tree settled"}}
            ],
        }))
        .unwrap(),
    )
    .unwrap();
    run(&[
        "run",
        "--account",
        "codex",
        "--model",
        "offline-loopback-v1",
        "--timeout",
        "15",
        "--",
        "synthetic tree prompt",
    ]);
    let tree = rusqlite::Connection::open(cut.source.join(FILES[2])).unwrap();
    let (tree_id, child, locator): (String, String, String) = tree
        .query_row(
            "SELECT tree_id,agent_id,session_locator FROM agent_nodes
         WHERE parent_agent_id IS NOT NULL AND status='failed'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    drop(tree);
    let mut paused: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/session-export-v13.json"
    ))
    .unwrap();
    paused["workspace_root"] = serde_json::json!(root.path());
    paused["queue"] = serde_json::json!(["paused cut input one", "paused cut input two"]);
    let paused_export = root.path().join("paused.json");
    record(&paused_export, &artifact::canonical(&paused).unwrap()).unwrap();
    let imported = run(&["session", "import", paused_export.to_str().unwrap()]);
    let imported = std::str::from_utf8(&imported)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("resume with: plakd run --session "))
        .unwrap();
    // All one-shot processes have returned. The synthetic topology and
    // portable import can leave custody recorded; release it with the predecessor.
    let source_trees = rusqlite::Connection::open(cut.source.join(FILES[2])).unwrap();
    let held: Vec<String> = source_trees
        .prepare("SELECT tree_id FROM agent_tree_custody WHERE released=0 ORDER BY tree_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    drop(source_trees);
    for held in held {
        run(&["tree", "release", &held, "--force"]);
    }
    trim_fixture_child_feed(&cut.source.join(FILES[0]), locator.parse().unwrap());
    let inventory = Path::new("deleted-artifacts/00000000-0000-0000-0000-000000000099.json");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(cut.source.join("deleted-artifacts"))
        .unwrap();
    let inventory_bytes = artifact::canonical(&serde_json::json!({
        "launch": root.path(), "worktrees": [], "references": [],
    }))
    .unwrap();
    record(&cut.source.join(inventory), &inventory_bytes).unwrap();
    let backup = root.path().join("backup");
    run(&["store", "backup", backup.to_str().unwrap(), "--stopped"]);
    let manifest = fs::read(backup.join("manifest.json")).unwrap();
    let expected = artifact::hex_digest(&Sha256::digest(&manifest));
    let staged = root.path().join("staged");
    let transfer = {
        let _host =
            crate::host_lock::HostLock::take_home_only(&paths, crate::build_identity::binary_id())
                .unwrap();
        let _writers = crate::writers::admission(&paths, true).unwrap();
        crate::home::state::with_cut_source(&paths, SOURCE_KEY, |sources| {
            // Only the shipping CLI accepts source manifests. This fixture
            // verified the pinned install-test executable's reported identity.
            super::super::prepare_qualified(
                &paths,
                &backup,
                "install-test-predecessor",
                &expected,
                &staged,
                sources,
            )
        })
        .unwrap()
    };
    let receipt: serde_json::Value = serde_json::from_slice(&transfer).unwrap();
    assert_eq!(fs::read(staged.join(inventory)).unwrap(), inventory_bytes);
    assert_eq!(receipt["runtime_heads_rehearsed"], sessions + 2);
    assert_eq!(receipt["artifact_inventory"]["jobs"]["files"], 1);
    assert!(
        receipt["candidate_inventory"]["effects"]["local_checkouts"]
            .as_u64()
            .unwrap()
            > 0
    );
    let image = fs::read(backup.join(FILES[0])).unwrap();
    assert_eq!(fs::read(staged.join(FILES[0])).unwrap(), image);
    let transfer_digest = artifact::hex_digest(&Sha256::digest(&transfer));
    promote(&paths, &staged, &transfer_digest, &mut io::sink()).unwrap();
    assert!(admits_native(&paths).unwrap());
    assert_eq!(
        fs::read(cut.native.join(inventory)).unwrap(),
        inventory_bytes
    );
    assert_eq!(fs::read(cut.native.join(FILES[0])).unwrap(), image);
    assert_eq!(
        fs::read(cut.native.join(&output_path)).unwrap(),
        output_bytes
    );
    let database = rusqlite::Connection::open_with_flags(
        format!("file:{}?immutable=1", cut.native.join(FILES[1]).display()),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW
            | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    let roots: (i64, i64) = database
        .query_row("SELECT count(*),sum(archived) FROM sessions", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(roots, (sessions + 3, 1));
    let queue: Vec<String> = database
        .prepare("SELECT text FROM queue_items WHERE session_id=?1 ORDER BY position")
        .unwrap()
        .query_map([imported], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(queue, ["paused cut input one", "paused cut input two"]);
    let prompts: i64 = database.query_row(
        "SELECT count(*) FROM transcript_rows WHERE json_extract(row,'$.text') LIKE 'synthetic cut prompt %'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(prompts, sessions);
    let carried_child: String = database
        .query_row(
            "SELECT locator FROM child_conversations WHERE tree_id=?1 AND agent_id=?2",
            (&tree_id, &child),
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(carried_child, locator);
    drop(database);
    let runtime = root.path().join("child-validation.sqlite3");
    super::super::create(&runtime)
        .unwrap()
        .write_all(&image)
        .unwrap();
    let worker = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (before, after) = worker.block_on(async {
        let sessions = plakous::sessions::AgentSessions::new(
            plakous::sessions::SessionBackend::sqlite(runtime).unwrap(),
        )
        .unwrap();
        crate::hosted::runtime::test_kit::cut_child_text(&sessions, locator.parse().unwrap())
            .await
            .unwrap()
    });
    assert!(
        before
            .iter()
            .any(|text| text.contains("synthetic child reply"))
    );
    assert_eq!(before, after);
    start_and_stop_candidate(&paths, root.path());
    assert!(cut.record(USED).exists());
    rollback(&paths, true, &mut io::sink()).unwrap();
    let intent: Intent = read_json(&cut.record(INTENT)).unwrap();
    check_image(&cut.source, &intent.source_sha256).unwrap();
    eprintln!(
        "predecessor cut: {} roots, one archived, one paused, one child with a trimmed fixture feed, retained job output, {} exact leases, unchanged runtime and rollback images",
        sessions + 3,
        sessions + 2,
    );
}

// Model a retained prefix in the predecessor's synthetic home without generating 64 MiB
// of feed. Keep the authentic suffix, checkpoint objects and receipts.
fn trim_fixture_child_feed(runtime: &Path, locator: plakous::sessions::SessionLocator) {
    let mut database = rusqlite::Connection::open(runtime).unwrap();
    let tx = database.transaction().unwrap();
    let session = locator.session_id().to_string();
    let (first, tail): (i64, i64) = tx
        .query_row(
            "SELECT feed_retained_from,feed_tail FROM sessions WHERE session_id=?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let floor = tail - 1;
    assert!(floor > first);
    let removed = tx
        .execute(
            "DELETE FROM session_feed WHERE session_id=?1 AND seq<?2",
            (&session, floor),
        )
        .unwrap();
    assert_eq!(i64::try_from(removed).unwrap(), floor - first);
    assert_eq!(
        tx.execute(
            "UPDATE sessions SET feed_retained_from=?2,
             feed_bytes=(SELECT sum(length(record)) FROM session_feed WHERE session_id=?1)
             WHERE session_id=?1",
            (&session, floor),
        )
        .unwrap(),
        1,
    );
    tx.commit().unwrap();
}

struct Gateway(Child);

fn start_and_stop_candidate(paths: &PlakPaths, root: &Path) {
    let binary = std::env::var_os("PLAK_TEST_BINARY").expect("install profile requires candidate");
    // Use the same private gateway, without provider credentials or an
    // offline provider injection in the candidate environment.
    let mut host = Gateway(
        Command::new(binary)
            .arg("host")
            .env_clear()
            .env("HOME", root.join("fake-home"))
            .env("XDG_STATE_HOME", root.join("xdg"))
            .env("PLAK_HOME", paths.home())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = host.0.stderr.take().unwrap();
    let (send, lines) = std::sync::mpsc::channel();
    let drain = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("candidate: {line}");
            let _ = send.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect(
                "candidate host should complete startup with the private uncredentialed gateway",
            );
        if line.starts_with("plakd host: startup complete") {
            break;
        }
        assert!(!line.starts_with("plakd host: startup failed"), "{line}");
    }
    std::os::unix::net::UnixStream::connect(paths.host_socket()).unwrap();
    let pid = rustix::process::Pid::from_raw(i32::try_from(host.0.id()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exit) = host.0.try_wait().unwrap() {
            assert!(exit.success(), "{exit}");
            break;
        }
        assert!(Instant::now() < deadline, "candidate did not stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    drain.join().unwrap();
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
