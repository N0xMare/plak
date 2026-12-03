use super::*;

const FAILURE: &str = concat!(
    "child session could not be created (Internal): ",
    "runner fixture did not answer the job read: the runner is unavailable: ",
    "the runner did not answer the owner transfer"
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Rollback,
    Absent,
    Accepted,
}

#[test]
fn pinned_predecessor_cut_recovers_a_sessionless_runner_refusal() {
    let directory = std::env::var_os("PLAK_STORE_CUT_SOURCE")
        .expect("prepare the pinned cut source with tools/gate/build_predecessor.py --store-cut");
    let old = PathBuf::from(directory).join("plakd");
    let candidate = PathBuf::from(
        std::env::var_os("PLAK_TEST_BINARY").expect("install profile requires the candidate build"),
    );
    let (fixture, _) = root_wake::child_fixture(false).expect("short fixture socket paths");
    let artifact = tempfile::tempdir_in(old.parent().unwrap().parent().unwrap()).unwrap();
    let snapshot = maintainer_layout(
        artifact.path(),
        old.parent().unwrap(),
        probe(&fixture, &old),
    );
    rehearse(&fixture, &old, &candidate, &snapshot, Case::Rollback);
    let (fixture, _) = root_wake::child_fixture(false).expect("short fixture socket paths");
    rehearse(&fixture, &old, &candidate, &snapshot, Case::Absent);
    let (fixture, _) = root_wake::child_fixture(false).expect("short fixture socket paths");
    rehearse(&fixture, &old, &candidate, &snapshot, Case::Accepted);
}

fn rehearse(fixture: &Fixture, old: &Path, candidate: &Path, snapshot: &Path, case: Case) {
    // 9p makes a real unbound child and finishes the parent. Replace its
    // definite pre-create refusal with 9p's legacy runner-fault decision.
    let child_script = fixture.root.join("child.json");
    let valid_child_script = std::fs::read(&child_script).unwrap();
    std::fs::write(&child_script, b"not a valid script").unwrap();
    let socket = fixture.gateway_socket();
    write_private(
        &fixture.home().join("gateway.toml"),
        &format!("socket = {:?}\n", socket.to_str().unwrap()),
    );
    let _gateway = start_gateway(fixture, old);
    let mut host =
        await_serving_predecessor(spawn_host(fixture.base_command_from(old).arg("host"))).unwrap();
    let mut client = Client::connect_at_version(&host.socket, source_wire_version(fixture, old));
    let (session, node) = create_root(&mut client, &fixture.workspace());
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "spawn a child that cannot start", ANSWER);
    let paths = PlakPaths::explicit(fixture.home());
    let live = paths.state_root().join("r28.e39.p39.t11");
    source::idle_locator(&read_only(&live.join("product.sqlite3")), &session, 1);
    drop(client);
    stop(&mut host);
    assert_eq!(blockers(&live), (0, 0, 0, 0));
    let child = record_legacy_refusal(&live.join("subagents.sqlite3"));
    let old_show = fixture
        .base_command_from(old)
        .args(["session", "show", &session])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&old_show.stdout)
            .contains("one or more child recovery heads could not be inspected")
    );
    // The candidate has a usable child binding, so replaying create rather
    // than settling the refusal would really create a new runtime session.
    std::fs::write(child_script, valid_child_script).unwrap();
    let accepted = (case != Case::Absent).then(|| {
        accepted_genesis(
            &live.join("runtime.sqlite3"),
            &node.tree_id,
            &child,
            fixture,
        )
    });

    let backup = fixture.root.join("stopped-backup");
    run(fixture
        .base_command_from(old)
        .args(["store", "backup", "--stopped"])
        .arg(&backup));
    let staged = fixture.root.join("staged");
    run(fixture
        .base_command_from(candidate)
        .args(["store", "stage-cut", "--backup"])
        .arg(&backup)
        .arg("--source-artifact")
        .arg(snapshot)
        .args([
            "--manifest-sha256",
            &hash(&backup.join("manifest.json")).1,
            "--into",
        ])
        .arg(&staged));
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
        .args(["--transfer-sha256", &hash(&staged.join("transfer.json")).1]));
    if case == Case::Rollback {
        run(fixture
            .base_command_from(candidate)
            .args(["store", "rollback-cut"]));
        assert_eq!(files.map(|name| hash(&live.join(name))), source);
        let genesis = accepted.expect("the rollback image carried an accepted create");
        assert!(
            read_only(&live.join("runtime.sqlite3"))
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE session_id=?1 AND archived=0)",
                    [genesis.session_id().to_string()],
                    |row| row.get::<_, bool>(0)
                )
                .unwrap()
        );
        run(fixture.base_command_from(old).args(["session", "list"]));
        return;
    }
    let show = || {
        run(fixture
            .base_command_from(candidate)
            .args(["session", "show", &session]))
    };
    let before_show = show();
    if accepted.is_some() {
        assert!(before_show.contains("(spawn create identity)"));
        assert!(!before_show.contains("Child inspection incomplete"));
    } else {
        assert!(before_show.contains("no child session (create refused; tree settlement pending)"));
    }
    let current = paths.state_root().join("r28.e39.p40");
    let runtime = current.join("runtime.sqlite3");
    let genesis_count = |path: &Path| {
        read_only(path)
            .query_row("SELECT count(*) FROM create_receipts", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    let before = genesis_count(&runtime);
    let mut host =
        await_serving_host(spawn_host(fixture.base_command_from(candidate).arg("host"))).unwrap();
    let mut client = Client::connect(&host);
    client.attach(4, &node);
    let timeout = if accepted.is_some() {
        "candidate did not settle the unstarted genesis"
    } else {
        "candidate did not settle the sessionless spawn"
    };
    eventually(timeout, || {
        read_only(&current.join("product.sqlite3"))
            .query_row(
                "SELECT n.status,a.status,a.failure_kind,a.turn_id,
                 EXISTS(SELECT 1 FROM node_session_heads h
                     WHERE h.tree_id=n.tree_id AND h.agent_id=n.agent_id)
             FROM agent_nodes n JOIN agent_attempts a USING(tree_id,attempt_id)
             WHERE n.agent_id=?1",
                [&child],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .unwrap()
            == (
                "failed".into(),
                "failed".into(),
                "spawn_refused".into(),
                None,
                false,
            )
    });
    drop(client);
    stop(&mut host);
    assert!(show().contains("no child session (spawn refused)"));
    assert_eq!(
        genesis_count(&runtime),
        before - i64::from(accepted.is_some())
    );
    if let Some(genesis) = accepted {
        let session = genesis.session_id().to_string();
        assert!(read_only(&runtime).query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM sessions WHERE session_id=?1)
                 AND EXISTS(SELECT 1 FROM delete_tombstones WHERE session_id=?1 AND initial_branch=?2 AND reclaimed_checkpoints=1)",
            (session, genesis.branch_id().to_string()),
            |row| row.get::<_, bool>(0),
        ).unwrap());
    }
    // Root attach advances runtime lease/feed evidence even though child
    // recovery never created or opened a child session.
    let rollback = fixture
        .base_command_from(candidate)
        .args(["store", "rollback-cut", "--discard-candidate"])
        .output()
        .unwrap();
    assert!(!rollback.status.success());
    assert!(
        String::from_utf8_lossy(&rollback.stderr)
            .contains("different commit receipts or feed history; fix forward")
    );
    assert!(
        live.is_file(),
        "predecessor refusal stub must remain in place"
    );
}

fn accepted_genesis(
    path: &Path,
    tree_id: &str,
    child: &str,
    fixture: &Fixture,
) -> plakous::sessions::SessionLocator {
    use plakous::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, SessionBackend,
        SessionOperationId,
    };
    use plakous_offline_crash_harness::{
        BoundaryController, protocol::CrashBoundary, text_runtime_binding,
    };

    // The 9p CLI creates the tree and seals the stopped backup, but has no
    // fixture for losing the reply to child attachment. Build only that
    // runtime evidence with the unchanged session API, not a SQL rewrite.
    let operation = SessionOperationId::new(format!("plak:spawn:{tree_id}:{child}")).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let sessions = AgentSessions::new(SessionBackend::sqlite(path).unwrap()).unwrap();
            let controller = BoundaryController::quiet_from_evidence_path(
                CrashBoundary::None,
                fixture.root.join("genesis-evidence.jsonl"),
            )
            .unwrap();
            let binding =
                text_runtime_binding(&fixture.workspace(), controller, "unused", "unused").unwrap();
            let CreateSessionOutcome::Created { session, .. } = sessions
                .create(CreateSessionRequest::new(operation.clone(), binding))
                .await
                .unwrap()
            else {
                panic!("expected an accepted genesis");
            };
            assert_eq!(
                session.release().await.unwrap(),
                AgentSessions::genesis_locator_for(&operation).unwrap()
            );
            AgentSessions::genesis_locator_for(&operation).unwrap()
        })
}

fn record_legacy_refusal(path: &Path) -> String {
    let mut db = Connection::open(path).unwrap();
    let tx = db.transaction().unwrap();
    let (tree, child, attempt, now): (String, String, String, i64) = tx
        .query_row(
            "SELECT n.tree_id,n.agent_id,a.attempt_id,a.ended_at FROM agent_nodes n
         JOIN agent_attempts a USING(tree_id,attempt_id)
         WHERE n.parent_agent_id IS NOT NULL AND n.session_locator IS NULL
           AND n.line_id IS NULL AND n.active_turn=0 AND a.turn_id IS NULL
           AND a.failure_kind='spawn_refused'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    let mut intent = json!({
        "attempt_id": attempt, "turn_id": null, "decision": "Retirement",
        "observed_at_ms": now, "closed": false, "submitted": false,
        "failure": {"kind": "session_retirement", "message": FAILURE}
    });
    intent.sort_all_objects();
    let intent = intent.to_string();
    assert_eq!(
        tx.execute(
            "UPDATE agent_operations SET operation_id=?1,tool_name='host_decision',
             canonical_request=?2,request_digest=?3,terminal_code=NULL,terminal_response=NULL
         WHERE tree_id=?4 AND caller_agent_id=?5 AND tool_name='spawn_refused'
             AND json_type(canonical_request,'$.outcome.SpawnRefused') IS NOT NULL",
            (
                format!("plak:host-decision:{child}:{attempt}:unbound:retirement"),
                &intent,
                hex(&Sha256::digest(intent.as_bytes())),
                &tree,
                &child
            )
        )
        .unwrap(),
        1
    );
    tx.execute(
        "UPDATE agent_nodes SET status='recovery_required' WHERE tree_id=?1 AND agent_id=?2",
        (&tree, &child),
    )
    .unwrap();
    tx.execute("UPDATE agent_attempts SET status='recovery_required',failure_kind='session_retirement',failure_message=?1 WHERE tree_id=?2 AND attempt_id=?3", (FAILURE,&tree,&attempt)).unwrap();
    tx.commit().unwrap();
    child
}
