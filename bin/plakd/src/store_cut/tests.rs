use super::*;

use crate::orchestration::store::schema::SCHEMA_OBJECTS;

fn legacy(source: &Path, cohort: Legacy) -> Connection {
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
        if *name != "product_schema" && tree == (cohort.file == FILES[2]) {
            connection.execute_batch(ddl).unwrap();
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

#[test]
fn source_custody_holder_prevents_staging() {
    let root = tempfile::tempdir().unwrap();
    let paths = crate::home::paths::PlakPaths::explicit(root.path().to_owned());
    let holders = paths.state_root().join(SOURCE_KEY).join("custody-hosts");
    fs::create_dir_all(&holders).unwrap();
    let file = create(&holders.join("fixture.lock")).unwrap();
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let stage = || panic!("must not stage while source custody is held");
    assert!(crate::home::state::with_cut_source::<()>(&paths, SOURCE_KEY, stage).is_err());
    drop(file);
    assert!(crate::home::state::with_cut_source(&paths, SOURCE_KEY, || Ok(())).is_ok());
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
