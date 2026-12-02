use super::*;
use rusqlite::{Connection, OpenFlags};

#[test]
fn pinned_predecessor_planned_stop_leaves_a_settled_cut_after_work_finishes() {
    let directory = std::env::var_os("PLAK_INSTALL_PREDECESSOR")
        .expect("prepare the pinned predecessor with tools/gate/build_predecessor.py");
    let old = PathBuf::from(directory).join("plakd");
    let (fixture, _) = root_wake::child_fixture(false).expect("short fixture socket paths");
    let info = probe(&fixture, &old);
    assert_eq!(info["state_key"], "r28.e39.p39.t11");
    let socket = fixture.gateway_socket();
    write_private(
        &fixture.home().join("gateway.toml"),
        &format!("socket = {:?}\n", socket.to_str().unwrap()),
    );
    let _gateway = start_gateway(&fixture, &old);
    let mut host = await_serving_predecessor(spawn_host(fixture.base_command_from(&old).args([
        "host",
        "--idle-release",
        "600",
    ])))
    .unwrap();
    let mut client = Client::connect_at_version(&host.socket, source_wire_version(&fixture, &old));
    let (session, node) = create_root(&mut client, &fixture.workspace());
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "settle the cut fixture", ANSWER);

    let paths = PlakPaths::explicit(fixture.home());
    let live = paths.state_root().join("r28.e39.p39.t11");
    eventually("predecessor never held root and child leases", || {
        let (leases, unsettled, _, custody) = blockers(&live);
        leases >= 2 && unsettled > 0 && custody > 0
    });
    let active = blockers(&live);
    std::fs::write(fixture.root.join("release-child"), []).unwrap();
    source::idle_locator(&read_only(&live.join("product.sqlite3")), &session, 2);
    eventually("predecessor child did not settle", || {
        blockers(&live).1 == 0
    });
    assert!(blockers(&live).0 > 0, "the host must release a real lease");
    drop(client);
    stop(&mut host);
    let stopped = blockers(&live);
    assert_eq!(
        stopped,
        (0, 0, 0, 0),
        "predecessor did not settle after stop"
    );

    let backup = fixture.root.join("stopped-cut-backup");
    run(fixture
        .base_command_from(&old)
        .args(["store", "backup", "--stopped"])
        .arg(&backup));
    assert_eq!(blockers(&backup), stopped);
    eprintln!(
        "predecessor cut blockers (leases, active/sealing nodes, pending effects, custody): live {active:?}; stopped {stopped:?}; backup {stopped:?}"
    );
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
