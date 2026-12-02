use super::*;

use crate::orchestration::store::schema::SCHEMA_OBJECTS;

const LEGACY_NODE: &str = "CREATE TABLE agent_nodes(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,parent_agent_id TEXT,depth INTEGER NOT NULL CHECK(depth>=0 AND depth<=4),description TEXT NOT NULL,prompt TEXT NOT NULL,output_schema_json TEXT NOT NULL,schema_digest TEXT NOT NULL,template TEXT,tuple_id TEXT NOT NULL,account TEXT NOT NULL,effort TEXT,status TEXT NOT NULL CHECK(status IN('pending','running','paused','sealing','completed','interrupted','failed','closed','recovery_required')),workspace_id TEXT NOT NULL,tier TEXT NOT NULL CHECK(tier IN('read_only','execute','mutate')),attempt_id TEXT,session_locator TEXT,path TEXT NOT NULL,branch TEXT,active_turn INTEGER NOT NULL CHECK(active_turn IN(0,1)),fold_order INTEGER CHECK(fold_order>=0),line_id TEXT CHECK(line_id IS NULL OR length(line_id)=36),epoch_no INTEGER NOT NULL CHECK(epoch_no>=0),runner_id TEXT CHECK(runner_id IS NULL OR length(runner_id)>0),workspace_root TEXT,workspace_cwd TEXT,parent_composition TEXT,CHECK((workspace_root IS NULL)=(workspace_cwd IS NULL)),PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))";
const LEGACY_LINE_INDEX: &str =
    "CREATE UNIQUE INDEX agent_nodes_line ON agent_nodes(line_id) WHERE line_id IS NOT NULL";

#[test]
fn installed_maintainer_predecessor_requires_exact_canonical_build_and_image() {
    let parent = tempfile::tempdir().unwrap();
    let binary = parent.path().join("plakd");
    fs::write(&binary, b"fixture executable").unwrap();
    let files: BTreeMap<_, _> = artifact::NAMES
        .into_iter()
        .map(|name| (name.to_owned(), artifact::FileFacts::read(&binary).unwrap()))
        .collect();
    let id = artifact::snapshot_id(&files);
    let root = parent.path().join(&id);
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let target = root.join("plakd");
    fs::rename(binary, &target).unwrap();
    let manifest = root.join(crate::snapshot_install::maintainer::MANIFEST);
    let facts = serde_json::json!({
        "snapshot_schema": 1, "platform": "x86_64-unknown-linux-gnu",
        "snapshot_id": id, "glibc": [2, 34, 0], "files": files,
        "build_info": {
            "binary_id": files["plakd"].display_id,
            "export": {"read": [12, 13], "write": 13},
            "flavor": "maintainer release",
            "gateway": {"served": [2], "spoken": [2]},
            "omitted_features": [], "product_version": "0.0.4",
            "revision": SOURCE_REVISION, "state_key": SOURCE_KEY, "test_hooks": false,
            "runner": {"protocol": 2, "retention": {"served": [2], "spoken": [2]}},
            "wire": {"number": 13, "schema_pin": "a".repeat(64)}
        }
    });
    let canonical = artifact::canonical(&facts).unwrap();
    let refuse_manifest = |bytes: &[u8], reason: &str| {
        fs::write(&manifest, bytes).unwrap();
        let error = source_artifact_id(&root).unwrap_err();
        assert!(
            error.message().starts_with("offline_cut_refused:"),
            "{error}"
        );
        assert!(error.message().contains(reason), "{error}");
    };
    fs::write(&manifest, &canonical).unwrap();
    assert_eq!(source_artifact_id(&root).unwrap(), id);
    let linked = parent.path().join("linked");
    std::os::unix::fs::symlink(&root, &linked).unwrap();
    assert!(
        source_artifact_id(&linked.join(""))
            .unwrap_err()
            .message()
            .contains("private owned directory")
    );
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    refuse_manifest(&canonical, "private owned directory");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let renamed = parent.path().join("renamed");
    fs::rename(&root, &renamed).unwrap();
    assert!(
        source_artifact_id(&renamed)
            .unwrap_err()
            .message()
            .contains("directory name differs")
    );
    fs::rename(renamed, &root).unwrap();
    refuse_manifest(&canonical[..canonical.len() - 1], "noncanonical");
    for (key, value, reason) in [
        (
            "revision",
            serde_json::json!("0".repeat(40)),
            "revision or state key",
        ),
        (
            "state_key",
            serde_json::json!("r28.e39.p40"),
            "revision or state key",
        ),
        (
            "binary_id",
            serde_json::json!("0".repeat(12)),
            "binary id differs",
        ),
        (
            "test_hooks",
            serde_json::json!(true),
            "maintainer snapshot build",
        ),
    ] {
        let mut changed = facts.clone();
        changed["build_info"][key] = value;
        refuse_manifest(&artifact::canonical(&changed).unwrap(), reason);
    }
    fs::write(&target, b"changed executable").unwrap();
    refuse_manifest(&canonical, "artifact digest mismatch");
    fs::write(&target, b"short").unwrap();
    refuse_manifest(&canonical, "artifact length mismatch");
    fs::remove_file(&target).unwrap();
    fs::create_dir(&target).unwrap();
    refuse_manifest(&canonical, "artifact input is not regular");
    fs::write(root.join("manifest.json"), b"ambiguous").unwrap();
    refuse_manifest(&canonical, "exactly one supported manifest");
}

#[test]
fn release_predecessor_can_omit_binary_id_but_must_match_the_image_digest() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let binary = root.path().join("plakd");
    fs::write(&binary, b"release fixture").unwrap();
    let files: BTreeMap<_, _> = artifact::NAMES
        .into_iter()
        .map(|name| (name.to_owned(), artifact::FileFacts::read(&binary).unwrap()))
        .collect();
    let id = artifact::snapshot_id(&files);
    let facts = serde_json::json!({
        "schema": 1, "revision": SOURCE_REVISION, "platform": "x86_64-unknown-linux-musl",
        "flavor": "release", "product_version": "0.0.4", "lock_sha256": "a".repeat(64),
        "toolchain": {
            "cargo": {"release": "1.100.0", "commit_hash": "b".repeat(9)},
            "rustc": {"release": "1.100.0", "commit_hash": "c".repeat(40),
                      "host": "x86_64-unknown-linux-gnu", "llvm_version": "22.1.0"}
        },
        "snapshot_id": id, "files": files,
        "build_info": {
            "export": {"read": [12,13], "write": 13},
            "flavor": "release", "gateway": {"served": [2], "spoken": [2]},
            "omitted_features": [], "product_version": "0.0.4",
            "revision": SOURCE_REVISION, "state_key": SOURCE_KEY, "test_hooks": false,
            "runner": {"protocol": 2, "retention": {"served": [2], "spoken": [2]}},
            "wire": {"number": 13, "schema_pin": "d".repeat(64)}
        }
    });
    fs::write(
        root.path().join("manifest.json"),
        artifact::canonical(&facts).unwrap(),
    )
    .unwrap();
    assert_eq!(source_artifact_id(root.path()).unwrap(), id);
    fs::write(binary, b"another fixture").unwrap();
    assert_eq!(
        source_artifact_id(root.path()).unwrap_err().message(),
        "offline_cut_refused: artifact digest mismatch"
    );
}

#[test]
fn a_live_predecessor_reservation_counts_as_pending_until_its_effect_settles() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join(FILES[0]);
    drop(SessionBackend::sqlite(&runtime).unwrap());
    drop(legacy(root.path(), COHORTS[0]));
    let tree = legacy(root.path(), COHORTS[1]);
    tree.execute_batch(
        "INSERT INTO agent_trees VALUES
           ('00000000-0000-4000-8000-000000000101','00000000-0000-4000-8000-000000000102',1,1,'live','single_lease','fixture','/fixture','{}',0,NULL);
         INSERT INTO agent_workspaces (
           tree_id,workspace_id,owner_agent_id,path,mode,status,base_commit,base_content,generation,conflict_paths
         ) VALUES ('00000000-0000-4000-8000-000000000101','private-text','00000000-0000-4000-8000-000000000102','/fixture','inherit','adopting','base','base',0,'[]');",
    ).unwrap();
    for i in 1..=21 {
        tree.execute(
            "INSERT INTO agent_commands VALUES ('00000000-0000-4000-8000-000000000101',?1,'00000000-0000-4000-8000-000000000102',NULL,'resume','fixture','[]',0,NULL,NULL,NULL)",
            [format!("00000000-0000-4000-8000-{i:012}")],
        ).unwrap();
    }
    let check = || {
        settled::require_settled_source(
            &runtime,
            &root.path().join(FILES[1]),
            &root.path().join(FILES[2]),
        )
    };
    let error = check().unwrap_err();
    assert_eq!(error.exit_code(), 5);
    let message = error.message();
    assert!(message.contains("pending_workspace_effects=1 [tree=00000000-0000-4000-8000-000000000101 node=00000000-0000-4000-8000-000000000102 workspace=sha256:"));
    assert!(!message.contains("private-text"));
    assert!(message.contains("unsettled_agent_commands=21"));
    assert_eq!(message.matches("command=").count(), 20);
    assert!(message.contains("command=00000000-0000-4000-8000-000000000020"));
    assert!(!message.contains("command=00000000-0000-4000-8000-000000000021"));
    tree.execute_batch(
        "UPDATE agent_workspaces SET status='active';
         UPDATE agent_commands SET withdrawn=1;",
    )
    .unwrap();
    check().unwrap();
}

#[test]
fn a_runner_read_refusal_without_a_create_receipt_blocks_the_cut() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join(FILES[0]);
    drop(SessionBackend::sqlite(&runtime).unwrap());
    drop(legacy_runner_read_refusal(root.path()));
    let check = || {
        settled::require_settled_source(
            &runtime,
            &root.path().join(FILES[1]),
            &root.path().join(FILES[2]),
        )
    };
    check().unwrap();
    let operation = crate::hosted::agent::children::spawn_child_operation_id("tree", "c1").unwrap();
    let genesis = plakous::sessions::AgentSessions::genesis_locator_for(&operation).unwrap();
    let db = Connection::open(&runtime).unwrap();
    db.execute(
        "INSERT INTO sessions VALUES(?1,?2,zeroblob(8),zeroblob(8),0,1,0,1,1,0)",
        (
            genesis.session_id().to_string(),
            genesis.branch_id().to_string(),
        ),
    )
    .unwrap();
    assert!(
        check()
            .unwrap_err()
            .message()
            .contains("held_child_nodes=1")
    );
}

fn legacy_runner_read_refusal(path: &Path) -> Connection {
    drop(legacy(path, COHORTS[0]));
    let tree = legacy(path, COHORTS[1]);
    tree.execute_batch(
        "INSERT INTO agent_trees VALUES ('tree','root',1,1,'live','single_lease','tuple','/work','{}',0,NULL);
         INSERT INTO agent_nodes(tree_id,agent_id,parent_agent_id,depth,description,prompt,
             output_schema_json,schema_digest,tuple_id,account,status,workspace_id,tier,path,
             active_turn,epoch_no,attempt_id,fold_order)
         VALUES ('tree','c1','root',1,'brief','','{}','schema','tuple','account',
             'recovery_required','workspace','read_only','/work',0,0,'c1-a1',1);
         INSERT INTO agent_attempts(tree_id,attempt_id,agent_id,status,turn_token,submit_harness_nudge,
             started_at,ended_at,elapsed_ms,turns,tool_calls,input_tokens,output_tokens,
             output_schema_json,schema_digest,applied_terminal_read_seqs,failure_kind,failure_message)
         VALUES ('tree','c1-a1','c1','recovery_required',1,0,1,2,0,0,0,0,0,'{}','schema','[]',
             'session_retirement','child session could not be created (Internal): runner test did not answer the job read: owner transfer failed');",
    ).unwrap();
    tree
}

#[tokio::test]
async fn held_spawn_genesis_requires_each_tree_and_runtime_fence() {
    use plakous::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, OpenSessionOutcome,
        OpenSessionRequest, SessionOperationId, SpawnGenesis,
    };
    use plakous_offline_crash_harness::{
        BoundaryController, protocol::CrashBoundary, text_runtime_binding,
    };
    use std::collections::BTreeSet;

    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join(FILES[0]);
    let backend = AgentSessions::new(SessionBackend::sqlite(&runtime).unwrap()).unwrap();
    let tree = legacy_runner_read_refusal(root.path());
    let operation = crate::hosted::agent::children::spawn_child_operation_id("tree", "c1").unwrap();
    let binding = || {
        text_runtime_binding(
            root.path(),
            BoundaryController::quiet_from_evidence_path(
                CrashBoundary::None,
                root.path().join("evidence"),
            )
            .unwrap(),
            "prompt",
            "answer",
        )
        .unwrap()
    };
    let CreateSessionOutcome::Created { session, .. } = backend
        .create(CreateSessionRequest::new(operation.clone(), binding()))
        .await
        .unwrap()
    else {
        panic!("accepted create");
    };
    let check = || {
        settled::require_settled_source(
            &runtime,
            &root.path().join(FILES[1]),
            &root.path().join(FILES[2]),
        )
    };
    let proof = || AgentSessions::inspect_spawn_genesis_sqlite(&runtime, &operation).unwrap();
    assert_eq!(proof(), SpawnGenesis::Other, "lease alone");
    assert!(
        check()
            .unwrap_err()
            .message()
            .contains("held_child_nodes=1")
    );
    let genesis = session.release().await.unwrap();
    let positive = || assert_eq!(check().unwrap(), BTreeSet::from([genesis.session_id()]));
    positive();
    let blocks = || {
        assert!(
            check()
                .unwrap_err()
                .message()
                .contains("held_child_nodes=1")
        );
    };
    for (change, undo) in [
        (
            "UPDATE agent_nodes SET active_turn=1",
            "UPDATE agent_nodes SET active_turn=0",
        ),
        (
            "UPDATE agent_nodes SET fold_order=NULL",
            "UPDATE agent_nodes SET fold_order=1",
        ),
        (
            "UPDATE agent_nodes SET session_locator='recorded'",
            "UPDATE agent_nodes SET session_locator=NULL",
        ),
        (
            "UPDATE agent_nodes SET line_id='00000000-0000-4000-8000-000000000001'",
            "UPDATE agent_nodes SET line_id=NULL",
        ),
        (
            "UPDATE agent_attempts SET turn_id='recorded'",
            "UPDATE agent_attempts SET turn_id=NULL",
        ),
        (
            "UPDATE agent_attempts SET retry_of='old'",
            "UPDATE agent_attempts SET retry_of=NULL",
        ),
        (
            "UPDATE agent_attempts SET tool_calls=1",
            "UPDATE agent_attempts SET tool_calls=0",
        ),
    ] {
        tree.execute_batch(change).unwrap();
        blocks();
        tree.execute_batch(undo).unwrap();
        positive();
    }
    for (id, kind) in [
        ("child_session:c1", "child_session"),
        ("plak:child_retirement:c1", "child_retirement"),
        ("plak:vcs_stage:fixture", "vcs_stage"),
        (
            "plak:unstarted_spawn_retirement:c1-a1",
            "unstarted_spawn_retirement",
        ),
    ] {
        tree.execute("INSERT INTO agent_operations VALUES ('tree',?1,'c1',?2,'{}','digest',NULL,NULL,NULL,NULL)", (id,kind)).unwrap();
        blocks();
        tree.execute("DELETE FROM agent_operations WHERE operation_id=?1", [id])
            .unwrap();
        positive();
    }
    let db = Connection::open(&runtime).unwrap();
    db.execute_batch(
        "CREATE TEMP TABLE duplicate AS SELECT * FROM branches;
         UPDATE duplicate SET branch_id='00000000-0000-4000-8000-000000000002';
         INSERT INTO branches SELECT * FROM duplicate;",
    )
    .unwrap();
    assert_eq!(proof(), SpawnGenesis::Other, "extra branch alone");
    blocks();
    db.execute_batch("DELETE FROM branches WHERE branch_id='00000000-0000-4000-8000-000000000002'")
        .unwrap();
    positive();
    db.execute_batch("UPDATE sessions SET feed_retained_from=2")
        .unwrap();
    assert_eq!(proof(), SpawnGenesis::Other, "pruned feed alone");
    blocks();
    db.execute_batch("UPDATE sessions SET feed_retained_from=1")
        .unwrap();
    positive();
    // A completed turn is held even after its lease has been released.
    let OpenSessionOutcome::Opened { session, .. } = backend
        .open(OpenSessionRequest::new(
            SessionOperationId::new("fixture-open").unwrap(),
            genesis,
            binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("open fixture");
    };
    session
        .agent()
        .prompt("work")
        .await
        .unwrap()
        .result()
        .await
        .unwrap();
    let head = session.release().await.unwrap();
    assert_ne!(head, genesis);
    blocks();
    let archived = backend.archive(head).await.unwrap();
    blocks();
    backend
        .delete(archived.session_id(), archived.archived_revision())
        .await
        .unwrap();
    assert_eq!(proof(), SpawnGenesis::Other, "tombstone alone");
    blocks();
}

#[tokio::test]
async fn held_spawn_genesis_refuses_a_seed_or_retirement_without_a_turn() {
    use plakous::model::{
        Actor, ContentBlock, ConversationItem, EntryId, HistorySegment, HistorySegmentKind,
        ModelId, Provenance, TextBlock,
    };
    use plakous::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, PortableSessionHistory,
    };
    use plakous_offline_crash_harness::{
        BoundaryController, protocol::CrashBoundary, text_runtime_binding,
    };

    let root = tempfile::tempdir().unwrap();
    let _tree = legacy_runner_read_refusal(root.path());
    let operation = crate::hosted::agent::children::spawn_child_operation_id("tree", "c1").unwrap();
    for seeded in [false, true] {
        let runtime = root.path().join(if seeded {
            "seed.sqlite"
        } else {
            "retire.sqlite"
        });
        let backend = AgentSessions::new(SessionBackend::sqlite(&runtime).unwrap()).unwrap();
        let binding = text_runtime_binding(
            root.path(),
            BoundaryController::quiet_from_evidence_path(
                CrashBoundary::None,
                root.path().join("evidence"),
            )
            .unwrap(),
            "prompt",
            "answer",
        )
        .unwrap();
        let mut request = CreateSessionRequest::new(operation.clone(), binding);
        if seeded {
            let item = ConversationItem::new(
                EntryId::try_from(uuid::Uuid::from_u128(7)).unwrap(),
                Actor::User,
                vec![ContentBlock::Text(
                    TextBlock::new("seeded item", None).unwrap(),
                )],
                Provenance::UserInput,
            )
            .unwrap();
            request = request.with_history(PortableSessionHistory::new(
                vec![HistorySegment::new(HistorySegmentKind::RecentIntent, vec![item]).unwrap()],
                "00ff".to_owned(),
                ModelId::new("probe-model").unwrap(),
            ));
        }
        let CreateSessionOutcome::Created { session, .. } = backend.create(request).await.unwrap()
        else {
            panic!("accepted create");
        };
        let genesis = session.release().await.unwrap();
        let check = || {
            settled::require_settled_source(
                &runtime,
                &root.path().join(FILES[1]),
                &root.path().join(FILES[2]),
            )
        };
        let blocks = || {
            assert!(
                check()
                    .unwrap_err()
                    .message()
                    .contains("held_child_nodes=1")
            );
        };
        if seeded {
            blocks();
        } else {
            assert!(check().unwrap().contains(&genesis.session_id()));
            let archived = backend.archive(genesis).await.unwrap();
            blocks();
            backend
                .delete(archived.session_id(), archived.archived_revision())
                .await
                .unwrap();
            blocks();
        }
    }
}

pub(super) fn legacy(source: &Path, cohort: Legacy) -> Connection {
    let connection = Connection::open(source.join(cohort.file)).unwrap();
    connection.execute_batch(&format!(
        "CREATE TABLE {}(singleton INTEGER PRIMARY KEY CHECK(singleton=1),instance_id TEXT NOT NULL UNIQUE,fingerprint TEXT NOT NULL)",
        cohort.identity,
    )).unwrap();
    connection
        .execute(
            &format!(
                "INSERT INTO {} VALUES(1,'source-instance',?1)",
                cohort.identity
            ),
            [cohort.fingerprint],
        )
        .unwrap();
    for (name, ddl) in SCHEMA_OBJECTS {
        let tree = name.starts_with("agent_") && *name != "agent_acknowledgements";
        if *name == "product_schema"
            || tree != (cohort.file == FILES[2])
            || matches!(
                *name,
                "child_conversations"
                    | "node_session_heads"
                    | "product_conversations"
                    | "conversation_ids"
                    | "root_conversation_identity_insert"
                    | "root_conversation_identity_delete"
                    | "child_conversation_identity_insert"
                    | "child_conversation_identity_delete"
            )
        {
            continue;
        }
        let ddl = if *name == "agent_nodes" {
            LEGACY_NODE.to_owned()
        } else {
            ddl.replace("REFERENCES conversation_ids(id)", "REFERENCES sessions(id)")
        };
        connection.execute_batch(&ddl).unwrap();
        if *name == "agent_nodes" {
            connection.execute_batch(LEGACY_LINE_INDEX).unwrap();
        }
    }
    connection
        .pragma_update(None, "user_version", cohort.version)
        .unwrap();
    connection
}

#[test]
fn a_scaled_sealed_product_fixture_preserves_rows_and_refuses_shape_drift() {
    let root = tempfile::tempdir().unwrap();
    let product = legacy(root.path(), COHORTS[0]);
    let tree = legacy(root.path(), COHORTS[1]);
    product.execute_batch(
        r#"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
         INSERT INTO sessions(id,revision,create_operation_id,workspace_root,workspace_identity,
          created_at,updated_at,node_tree_id,node_agent_id,archived)
         SELECT 'session-'||i,1,'create-'||i,'/work','workspace',i,i,'tree-'||i,'root',i%2 FROM n;
         INSERT INTO transcript_rows SELECT id,1,0,0,'{"kind":"user","text":"fixture"}',NULL FROM sessions;
         INSERT INTO identity_bindings SELECT create_operation_id,'create',id,'binding',NULL,NULL FROM sessions;"#,
    ).unwrap();
    tree.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1024)
         INSERT INTO agent_trees
         SELECT 'tree-'||i,'root',1,1,'restored_paused','single_lease','tuple','/work','{}',0,NULL FROM n;
         WITH RECURSIVE depths(d) AS (VALUES(0) UNION ALL SELECT d+1 FROM depths WHERE d<4)
         INSERT INTO agent_nodes(tree_id,agent_id,parent_agent_id,depth,description,prompt,output_schema_json,
             schema_digest,tuple_id,account,status,workspace_id,tier,path,active_turn,epoch_no)
         SELECT tree_id,CASE d WHEN 0 THEN 'root' ELSE 'c'||d END,
             CASE d WHEN 0 THEN NULL WHEN 1 THEN 'root' ELSE 'c'||(d-1) END,
             d,'description','prompt','{}','schema','tuple','account','paused','workspace','read_only','/work',0,0
         FROM agent_trees CROSS JOIN depths;
         UPDATE agent_nodes SET
             session_locator='11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222/33333333-3333-4333-8333-333333333333',
             line_id='44444444-4444-4444-8444-444444444444'
         WHERE tree_id='tree-1' AND agent_id='c4';
         INSERT INTO agent_tree_custody
         SELECT tree_id,5,'fixture','fixture',NULL,'fixture',1,2,1 FROM agent_trees;",
    ).unwrap();
    let transferred = root.path().join("merged.sqlite3");
    let authorities = transform(root.path(), &transferred).unwrap();
    for table in ["sessions", "transcript_rows", "identity_bindings"] {
        assert_eq!(authorities[table].rows, 4096);
    }
    for table in ["agent_trees", "agent_tree_custody"] {
        assert_eq!(authorities[table].rows, 1024);
    }
    assert_eq!(authorities["agent_nodes"].rows, 5120);
    let merged = Connection::open(&transferred).unwrap();
    let selected: (String, String) = merged.query_row(
        "SELECT c.role,h.line_id FROM product_conversations c JOIN node_session_heads h ON h.child_id=c.id
         WHERE c.tree_id='tree-1' AND c.agent_id='c4'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(
        selected,
        (
            "child".into(),
            "44444444-4444-4444-8444-444444444444".into()
        )
    );
    let runtime_path = root.path().join(FILES[0]);
    let runtime = Connection::open(&runtime_path).unwrap();
    runtime
        .execute_batch(
            "CREATE TABLE branches(session_id,branch_id,checkpoint_id,line_id,line_generation);
             INSERT INTO branches VALUES
               ('11111111-1111-4111-8111-111111111111','22222222-2222-4222-8222-222222222222',
                '33333333-3333-4333-8333-333333333333','44444444-4444-4444-8444-444444444444',X'0000000000000002'),
               ('11111111-1111-4111-8111-111111111112','22222222-2222-4222-8222-222222222223',
                '33333333-3333-4333-8333-333333333334','44444444-4444-4444-8444-444444444444',X'0000000000000001'),
               ('11111111-1111-4111-8111-111111111113','22222222-2222-4222-8222-222222222224',
                '33333333-3333-4333-8333-333333333335','44444444-4444-4444-8444-444444444445',X'0000000000000001');",
        )
        .unwrap();
    drop(runtime);
    history::seed(&runtime_path, &transferred).unwrap();
    let predecessor: String = merged
        .query_row(
            "SELECT p.runtime_session FROM node_session_heads n
             JOIN child_conversations current ON current.id=n.child_id
             JOIN child_conversations p ON p.id=current.predecessor_id",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(predecessor, "11111111-1111-4111-8111-111111111112");
    let all_children: i64 = merged
        .query_row("SELECT count(*) FROM child_conversations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(all_children, 2);
    assert!(
        crate::orchestration::store::schema::SCHEMA
            .inspect(&transferred)
            .is_ok()
    );
    assert!(transform(root.path(), &transferred).is_err());
    assert!(inspect(&product, COHORTS[0]).is_ok());
    tree.execute_batch("CREATE TABLE unexpected(x)").unwrap();
    assert!(inspect(&tree, COHORTS[1]).is_err());
}

#[test]
fn runtime_admission_does_not_change_the_sealed_image() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join(FILES[0]);
    create(&runtime).unwrap();
    drop(SessionBackend::sqlite(&runtime).unwrap());
    let before = fs::read(&runtime).unwrap();
    let image = Image {
        name: FILES[0].to_owned(),
        bytes: before.len() as u64,
        sha256: artifact::hex_digest(&Sha256::digest(&before)),
    };
    let validation = root.path().join("validation.sqlite3");
    qualify_runtime(&runtime, &validation, &image).unwrap();
    assert_eq!(fs::read(&runtime).unwrap(), before);
    fs::write(&runtime, &before[..before.len() / 2]).unwrap();
    assert!(qualify_runtime(&runtime, &root.path().join("torn.sqlite3"), &image).is_err());
}

#[tokio::test]
async fn a_valid_sqlite_image_with_a_corrupt_runtime_receipt_is_refused() {
    use plakous::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, OpenSessionOutcome,
        OpenSessionRequest, SessionOperationId,
    };
    use plakous_offline_crash_harness::{
        BoundaryController, protocol::CrashBoundary, text_runtime_binding,
    };

    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join(FILES[0]);
    create(&runtime).unwrap();
    let sessions = AgentSessions::new(SessionBackend::sqlite(&runtime).unwrap()).unwrap();
    let binding = || {
        text_runtime_binding(
            root.path(),
            BoundaryController::quiet_from_evidence_path(
                CrashBoundary::None,
                root.path().join("evidence"),
            )
            .unwrap(),
            "synthetic",
            "synthetic",
        )
        .unwrap()
    };
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("cut-audit-fixture").unwrap(),
            binding(),
        ))
        .await
        .unwrap()
    else {
        panic!("expected a fresh session");
    };
    let locator = session.release().await.unwrap();
    drop(sessions);
    let source_probe = root.path().join("source-reopen.sqlite3");
    let candidate_probe = root.path().join("candidate-reopen.sqlite3");
    let sealed = fs::read(&runtime).unwrap();
    for path in [&source_probe, &candidate_probe] {
        create(path).unwrap().write_all(&sealed).unwrap();
    }
    let compare = {
        let source_probe = source_probe.clone();
        let candidate_probe = candidate_probe.clone();
        move || {
            let expected = [(locator.session_id(), locator.branch_id())]
                .into_iter()
                .collect();
            identities::compare_live_heads(&source_probe, &candidate_probe, &expected).unwrap()
        }
    };
    assert_eq!(tokio::task::spawn_blocking(compare).await.unwrap(), 1);
    for probe in [&source_probe, &candidate_probe] {
        let sessions = AgentSessions::new(SessionBackend::sqlite(probe).unwrap()).unwrap();
        let OpenSessionOutcome::Opened { session, .. } = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new("cut-open-fixture").unwrap(),
                locator,
                binding(),
            ))
            .await
            .unwrap()
        else {
            panic!("expected a quiescent reopen");
        };
        assert_eq!(session.release().await.unwrap(), locator);
    }
    assert_eq!(fs::read(&runtime).unwrap(), sealed);
    let db = Connection::open(&runtime).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE create_receipts SET receipt_integrity=zeroblob(32)",
            []
        )
        .unwrap(),
        1
    );
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    check_integrity(&db).unwrap();
    drop(db);
    let before = fs::read(&runtime).unwrap();
    let image = Image {
        name: FILES[0].into(),
        bytes: before.len() as u64,
        sha256: artifact::hex_digest(&Sha256::digest(&before)),
    };
    let refusal =
        qualify_runtime(&runtime, &root.path().join("validation.sqlite3"), &image).unwrap_err();
    assert!(
        refusal
            .message()
            .contains("runtime authority audit refused")
    );
    assert_eq!(fs::read(&runtime).unwrap(), before);
}

#[test]
fn source_custody_holder_prevents_staging() {
    let root = tempfile::tempdir().unwrap();
    let paths = crate::home::paths::PlakPaths::explicit(root.path().to_owned());
    let holders = paths.state_root().join(SOURCE_KEY).join("custody-hosts");
    fs::create_dir_all(&holders).unwrap();
    let file = create(&holders.join("fixture.lock")).unwrap();
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let stage = |_: &[(std::path::PathBuf, Connection)]| {
        panic!("must not stage while source custody is held")
    };
    assert!(crate::home::state::with_cut_source::<()>(&paths, SOURCE_KEY, stage).is_err());
    drop(file);
    assert!(crate::home::state::with_cut_source(&paths, SOURCE_KEY, |_| Ok(())).is_ok());
}

#[test]
fn copying_candidate_files_into_state_does_not_activate_them() {
    let root = tempfile::tempdir().unwrap();
    let paths = crate::home::paths::PlakPaths::explicit(root.path().to_owned());
    let source = paths.state_root().join(SOURCE_KEY);
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(paths.state_dir()).unwrap();
    create(&paths.product_database()).unwrap();
    let refusal = crate::home::state::refuse_unqualified_cut(&paths).unwrap_err();
    assert!(refusal.starts_with("offline_cut_required:"));
}

#[test]
fn a_valid_backup_with_a_stale_value_is_not_the_final_source_cut() {
    let root = tempfile::tempdir().unwrap();
    let source = Connection::open(root.path().join("source.sqlite3")).unwrap();
    source
        .execute_batch(
            "PRAGMA journal_mode=WAL;
         CREATE TABLE facts(id TEXT PRIMARY KEY, value BLOB NOT NULL);
         INSERT INTO facts VALUES ('same-id', x'0102');",
        )
        .unwrap();
    let backup = root.path().join("backup.sqlite3");
    create(&backup).unwrap();
    let mut sealed = Connection::open(&backup).unwrap();
    rusqlite::backup::Backup::new(&source, &mut sealed)
        .unwrap()
        .run_to_completion(16, std::time::Duration::ZERO, None)
        .unwrap();
    drop(sealed);
    let initial = qualify_final_cut(&source, &backup, "fixture").unwrap();
    assert_eq!(initial.tables["facts"].rows, 1);
    source
        .execute("UPDATE facts SET value=x'0304' WHERE id='same-id'", [])
        .unwrap();
    let refusal = qualify_final_cut(&source, &backup, "fixture").unwrap_err();
    assert!(
        refusal
            .message()
            .contains("not the final stopped source cut")
    );
}

#[test]
fn rejected_staging_cannot_replace_a_complete_candidate() {
    let root = tempfile::tempdir().unwrap();
    let directory = File::open(root.path()).unwrap();
    let first = private_temp(root.path()).unwrap();
    let second = private_temp(root.path()).unwrap();
    let name = std::ffi::OsStr::new("candidate");
    fs::write(first.path().join("transfer.json"), b"complete").unwrap();
    fs::write(second.path().join("transfer.json"), b"incomplete").unwrap();
    publish(&directory, &first, name).unwrap();
    assert!(publish(&directory, &second, name).is_err());
    assert_eq!(
        fs::read(root.path().join(name).join("transfer.json")).unwrap(),
        b"complete"
    );
}

#[test]
fn publication_process_kill_is_absent_or_complete() {
    use std::os::unix::process::ExitStatusExt as _;
    const FILTER: &str = "store_cut::tests::publication_process_kill_is_absent_or_complete";
    const CHILD: &str = "PLAK_CUT_PUBLICATION_TEST_DIRECTORY";
    const AFTER: &str = "PLAK_CUT_PUBLICATION_TEST_AFTER_RENAME";
    let name = std::ffi::OsStr::new("candidate");
    if let Some(path) = std::env::var_os(CHILD) {
        let path = std::path::PathBuf::from(path);
        let after = std::env::var_os(AFTER).is_some();
        let stage = private_temp(&path).unwrap();
        let mut marker = create(&stage.path().join("transfer.json")).unwrap();
        marker.write_all(b"complete").unwrap();
        marker.sync_all().unwrap();
        File::open(stage.path()).unwrap().sync_all().unwrap();
        let directory = File::open(&path).unwrap();
        publish_with(&directory, &stage, name, |renamed| {
            if renamed == after {
                rustix::process::kill_process(
                    rustix::process::getpid(),
                    rustix::process::Signal::KILL,
                )
                .unwrap();
            }
        })
        .unwrap();
        panic!("publication boundary did not kill the subprocess");
    }
    for after in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", FILTER])
            .env(CHILD, root.path())
            .env_remove(AFTER);
        if after {
            child.env(AFTER, "1");
        }
        assert_eq!(
            child.status().unwrap().signal(),
            Some(rustix::process::Signal::KILL.as_raw())
        );
        let target = root.path().join(name);
        if after {
            assert_eq!(fs::read(target.join("transfer.json")).unwrap(), b"complete");
            let staged = private_temp(root.path()).unwrap();
            assert!(publish(&File::open(root.path()).unwrap(), &staged, name).is_err());
        } else {
            assert!(!target.exists());
        }
    }
}

#[test]
fn a_crash_during_the_product_transaction_cannot_publish_a_partial_transfer() {
    use std::os::unix::process::ExitStatusExt as _;

    const TEST: &str = "store_cut::tests::a_crash_during_the_product_transaction_cannot_publish_a_partial_transfer";
    const DIRECTORY: &str = "PLAK_CUT_TRANSACTION_TEST_DIRECTORY";
    const COMMITTED: &str = "PLAK_CUT_TRANSACTION_TEST_AFTER_COMMIT";
    if let Some(root) = std::env::var_os(DIRECTORY) {
        let root = std::path::PathBuf::from(root);
        let after = std::env::var_os(COMMITTED).is_some();
        transform_at_boundary(
            &root,
            &root.join("unpublished.sqlite3"),
            |_| Ok(()),
            |committed| {
                if committed == after {
                    rustix::process::kill_process(
                        rustix::process::getpid(),
                        rustix::process::Signal::KILL,
                    )
                    .unwrap();
                }
            },
        )
        .unwrap();
        panic!("transaction boundary did not kill the subprocess");
    }

    for after in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let source = legacy(root.path(), COHORTS[0]);
        source.execute_batch(
            "INSERT INTO sessions(id,revision,create_operation_id,workspace_root,workspace_identity,
               created_at,updated_at,node_tree_id,node_agent_id,archived)
             VALUES('root',1,'create-root','/work','workspace',1,1,'tree','root',1);
             INSERT INTO identity_bindings VALUES('create-root','create','root','binding',NULL,NULL);",
        ).unwrap();
        drop(source);
        drop(legacy(root.path(), COHORTS[1]));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", TEST])
            .env(DIRECTORY, root.path())
            .env_remove(COMMITTED);
        if after {
            child.env(COMMITTED, "yes");
        }
        assert_eq!(
            child.status().unwrap().signal(),
            Some(rustix::process::Signal::KILL.as_raw())
        );
        let interrupted = root.path().join("unpublished.sqlite3");
        let staged = Connection::open(&interrupted).unwrap();
        let rows: (i64, i64) = staged
            .query_row(
                "SELECT (SELECT count(*) FROM sessions),(SELECT count(*) FROM identity_bindings)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(rows, (i64::from(after), i64::from(after)));
        assert!(!root.path().join("transfer.json").exists());
        assert!(transform(root.path(), &interrupted).is_err());
        let rerun = transform(root.path(), &root.path().join("rerun.sqlite3")).unwrap();
        assert_eq!(rerun["sessions"].rows, 1);
        assert_eq!(rerun["identity_bindings"].rows, 1);
    }
}

#[test]
fn sqlite_capacity_refusal_rolls_back_the_staged_authority() {
    let root = tempfile::tempdir().unwrap();
    let source = legacy(root.path(), COHORTS[0]);
    source.execute_batch(
        "INSERT INTO sessions(id,revision,create_operation_id,workspace_root,workspace_identity,
           created_at,updated_at,node_tree_id,node_agent_id,archived,title)
         VALUES('root',1,'create-root','/work','workspace',1,1,'tree','root',1,hex(zeroblob(1048576)));",
    ).unwrap();
    drop(source);
    drop(legacy(root.path(), COHORTS[1]));
    let target = root.path().join("unpublished.sqlite3");
    let refusal = transform_at_boundary(
        root.path(),
        &target,
        |database| {
            let pages: i64 = database
                .query_row("PRAGMA page_count", [], |row| row.get(0))
                .map_err(sql)?;
            database
                .pragma_update(None, "max_page_count", pages)
                .map_err(sql)
        },
        |_| panic!("the full transaction must not reach its commit boundary"),
    )
    .unwrap_err();
    assert!(refusal.message().contains("insufficient storage"));
    let partial = Connection::open(target).unwrap();
    let sessions: i64 = partial
        .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sessions, 0);
    assert!(!root.path().join("transfer.json").exists());
}
