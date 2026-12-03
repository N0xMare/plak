use super::*;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest as _, Sha256};
use std::io::Read as _;
use std::os::unix::fs::symlink as snapshot_link;

mod never_created;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopCase {
    Settled,
    RootAndChild,
    ChildOnly,
}

#[test]
fn pinned_predecessor_planned_stop_distinguishes_handoff_from_settled_cut() {
    let directory = std::env::var_os("PLAK_STORE_CUT_SOURCE")
        .expect("prepare the pinned cut source with tools/gate/build_predecessor.py --store-cut");
    let old = PathBuf::from(directory).join("plakd");
    let candidate = PathBuf::from(
        std::env::var_os("PLAK_TEST_BINARY").expect("install profile requires the candidate build"),
    );
    let (fixture, _) = root_wake::child_fixture(false).expect("short fixture socket paths");
    let info = probe(&fixture, &old);
    assert_eq!(info["state_key"], "r28.e39.p39.t11");
    let artifact = tempfile::tempdir_in(old.parent().unwrap().parent().unwrap()).unwrap();
    let snapshot = maintainer_layout(artifact.path(), old.parent().unwrap(), info);
    stopped_cut(&fixture, &old, &candidate, &snapshot, StopCase::Settled);

    let (fixture, mut script) =
        root_wake::child_fixture(false).expect("short fixture socket paths");
    script["steps"][1]["stream"] = json!([
        {"text": PREFIX}, {"gate": {"file": fixture.root.join("unreleased-root")}}
    ]);
    fixture.write_script(&script);
    stopped_cut(
        &fixture,
        &old,
        &candidate,
        &snapshot,
        StopCase::RootAndChild,
    );

    let (fixture, _) = root_wake::child_fixture(false).expect("short fixture socket paths");
    stopped_cut(&fixture, &old, &candidate, &snapshot, StopCase::ChildOnly);
}

fn stopped_cut(fixture: &Fixture, old: &Path, candidate: &Path, snapshot: &Path, case: StopCase) {
    let socket = fixture.gateway_socket();
    write_private(
        &fixture.home().join("gateway.toml"),
        &format!("socket = {:?}\n", socket.to_str().unwrap()),
    );
    let _gateway = start_gateway(fixture, old);
    let mut host = await_serving_predecessor(spawn_host(fixture.base_command_from(old).args([
        "host",
        "--idle-release",
        "600",
    ])))
    .unwrap();
    let mut client = Client::connect_at_version(&host.socket, source_wire_version(fixture, old));
    let (session, node) = create_root(&mut client, &fixture.workspace());
    let attachment = client.attach(2, &node);
    client.prompt(
        3,
        attachment,
        "exercise the cut",
        if case == StopCase::RootAndChild {
            PREFIX
        } else {
            ANSWER
        },
    );

    let paths = PlakPaths::explicit(fixture.home());
    let live = paths.state_root().join("r28.e39.p39.t11");
    eventually("predecessor never held root and child leases", || {
        let (leases, unsettled, _, custody) = blockers(&live);
        leases >= 2 && unsettled > 0 && custody > 0
    });
    let active = blockers(&live);
    if case == StopCase::Settled {
        std::fs::write(fixture.root.join("release-child"), []).unwrap();
        source::idle_locator(&read_only(&live.join("product.sqlite3")), &session, 2);
        eventually("predecessor child did not settle", || {
            blockers(&live).1 == 0
        });
    } else if case == StopCase::ChildOnly {
        source::idle_locator(&read_only(&live.join("product.sqlite3")), &session, 1);
        assert!(blockers(&live).1 > 0, "only the root may have finished");
    }
    let child: String = read_only(&live.join("subagents.sqlite3"))
        .query_row(
            "SELECT agent_id FROM agent_nodes WHERE parent_agent_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(blockers(&live).0 > 0, "the host must release a real lease");
    drop(client);
    stop(&mut host);
    let stopped = blockers(&live);
    assert_eq!(
        stopped,
        (0, 0, 0, 0),
        "fixture must distinguish handoff debt from process occupancy"
    );

    let backup = fixture.root.join("stopped-cut-backup");
    run(fixture
        .base_command_from(old)
        .args(["store", "backup", "--stopped"])
        .arg(&backup));
    eprintln!(
        "predecessor occupancy (leases, active/sealing nodes, pending effects, custody): live {active:?}; stopped {stopped:?}; case={case:?}"
    );
    let digest = hash(&backup.join("manifest.json")).1;
    let staged = fixture.root.join("staged");
    let stage = fixture
        .base_command_from(candidate)
        .args(["store", "stage-cut", "--backup"])
        .arg(&backup)
        .arg("--source-artifact")
        .arg(snapshot)
        .args(["--manifest-sha256", digest.as_str(), "--into"])
        .arg(&staged)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&stage.stderr);
    if case != StopCase::Settled {
        assert_eq!(stage.status.code(), Some(5), "{stderr}");
        assert!(
            stderr.contains("offline_cut_refused: unsettled source"),
            "{stderr}"
        );
        let held = format!("held_child_nodes=1 [tree={} node={child}]", node.tree_id);
        assert!(stderr.contains(&held), "{stderr}");
        if case == StopCase::ChildOnly {
            assert!(
                stderr.contains(&format!("unsettled source ({held});")),
                "{stderr}"
            );
        } else {
            assert!(
                stderr.contains(&format!("root_continuations=1 [session={session}]")),
                "{stderr}"
            );
        }
        assert!(stderr.contains("fresh stopped backup"), "{stderr}");
        assert!(!staged.exists());
        assert!(live.is_dir());
        eprintln!("{stderr}");
        return;
    }
    assert!(stage.status.success(), "{stderr}");
    let transfer = staged.join("transfer.json");
    let receipt: Value = serde_json::from_slice(&std::fs::read(&transfer).unwrap()).unwrap();
    assert_eq!(
        receipt["source_artifact"],
        snapshot.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(
        hash(&backup.join("runtime.sqlite3")),
        hash(&staged.join("runtime.sqlite3"))
    );
    let files = ["runtime.sqlite3", "product.sqlite3", "subagents.sqlite3"];
    let source = files.map(|name| hash(&live.join(name)));
    run(fixture
        .base_command_from(candidate)
        .args(["store", "promote-cut", "--from"])
        .arg(&staged)
        .args(["--transfer-sha256", &hash(&transfer).1]));
    let socket = fixture.root.join("verify.sock");
    let mut verifier =
        verify_only::start_verification(&mut fixture.base_command_from(candidate), &socket);
    let mut operator = Client::connect(&verifier);
    assert!(operator.rows(1).iter().any(|row| row.session == session));
    stop(&mut verifier);
    let plain = fixture
        .base_command_from(candidate)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(!plain.status.success());
    assert!(String::from_utf8_lossy(&plain.stderr).contains("sealed image"));
    let sidecar = paths.runtime_database().with_extension("sqlite3-shm");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sidecar)
        .unwrap();
    let refused = fixture
        .base_command_from(candidate)
        .args(["doctor", "--verify-cut", "--json"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("without SQLite sidecars"));
    std::fs::remove_file(sidecar).unwrap();
    let health: Value = serde_json::from_str(&run(fixture.base_command_from(candidate).args([
        "doctor",
        "--verify-cut",
        "--json",
    ])))
    .unwrap();
    assert_eq!(health["summary"]["failures"], 0);
    let status: Value = serde_json::from_str(&run(fixture
        .base_command_from(candidate)
        .args(["store", "cut-status"])))
    .unwrap();
    assert_eq!(status["candidate_write_admitted"], false);
    run(fixture
        .base_command_from(candidate)
        .args(["store", "rollback-cut"]));
    assert_eq!(files.map(|name| hash(&live.join(name))), source);
    assert_eq!(blockers(&backup), stopped);
    run(fixture.base_command_from(old).args(["session", "list"]));
    eprintln!(
        "settled 9p backup admitted through maintainer artifact layout; rollback without discard restored all source images"
    );
}

fn hash(path: &Path) -> (u64, String) {
    let mut image = std::fs::File::open(path).unwrap();
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut length = 0;
    loop {
        let read = image.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        length += u64::try_from(read).unwrap();
        digest.update(&buffer[..read]);
    }
    (length, hex(&digest.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                char::from(DIGITS[usize::from(byte >> 4)]),
                char::from(DIGITS[usize::from(byte & 15)]),
            ]
        })
        .collect()
}

fn maintainer_layout(parent: &Path, pinned: &Path, mut info: Value) -> PathBuf {
    // The cut fixture's 9p image is test-enabled. Give its measured bytes the
    // deployment manifest layout; the real no-hook 9p artifact is separate
    // from the install test inputs.
    assert_eq!(info["test_hooks"], true);
    info["flavor"] = json!("maintainer release");
    info["test_hooks"] = json!(false);
    let mut key = Sha256::new();
    let mut files = serde_json::Map::new();
    for name in ["plakd", "plakous-js-host", "plakous-py-host"] {
        let (length, sha256) = hash(&pinned.join(name));
        key.update(format!("{name} {sha256}\n"));
        files.insert(
            name.into(),
            json!({"length": length, "sha256": sha256, "display_id": &sha256[..12]}),
        );
    }
    assert_eq!(info["binary_id"], files["plakd"]["display_id"]);
    let snapshot_id = hex(&key.finalize());
    let directory = parent.join(&snapshot_id);
    std::fs::create_dir(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::hard_link(pinned.join("plakd"), directory.join("plakd")).unwrap();
    for name in ["plakous-js-host", "plakous-py-host"] {
        snapshot_link(pinned.join(name), directory.join(name)).unwrap();
    }
    let (platform, glibc) = if cfg!(target_env = "gnu") {
        ("x86_64-unknown-linux-gnu", json!([2, 34, 0]))
    } else {
        ("x86_64-unknown-linux-musl", Value::Null)
    };
    let mut manifest = json!({"snapshot_schema": 1, "platform": platform,
        "snapshot_id": snapshot_id, "files": files, "build_info": info, "glibc": glibc});
    manifest.sort_all_objects();
    write_private(
        &directory.join("deploy-manifest.json"),
        &format!("{manifest}\n"),
    );
    directory
}

fn blockers(directory: &Path) -> (i64, i64, i64, i64) {
    let runtime = read_only(&directory.join("runtime.sqlite3"));
    let tree = read_only(&directory.join("subagents.sqlite3"));
    let count =
        |db: &Connection, query| db.query_row(query, [], |row| row.get::<_, i64>(0)).unwrap();
    (
        count(
            &runtime,
            "SELECT count(*) FROM branches WHERE active_owner IS NOT NULL",
        ),
        count(
            &tree,
            "SELECT count(*) FROM agent_nodes WHERE active_turn<>0 OR status='sealing'",
        ),
        count(&runtime, "SELECT count(*) FROM runtime_move_lines")
            + count(
                &tree,
                "SELECT count(*) FROM agent_workspaces WHERE status IN ('adopting','discarding')",
            )
            + count(
                &tree,
                "SELECT count(*) FROM agent_operations WHERE tool_name='epoch_pending'",
            ),
        count(
            &tree,
            "SELECT count(*) FROM agent_tree_custody WHERE released=0",
        ),
    )
}

fn read_only(path: &Path) -> Connection {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    db
}
