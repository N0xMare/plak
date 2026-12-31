use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::json;

use super::*;
use crate::hosted::cloud::sql::{
    Bind, Database, NativeDatabase, NativeTransaction, QueryOutcome, Row, Sql,
};
use crate::hosted::cloud::{Object, RevisionCodec};
use crate::orchestration::tree::{NodePlacement, ProductAgentTree, TreeStoreErrorKind};

const TREE_ID: &str = "00000000-0000-4000-8000-000000000030";

/// Exact frozen revision-3 Tree catalog (the SQLite-only cut floor):
/// admission table, coordinator tables, object protocol + timer tables,
/// and all rev-3 agent-tree and product tables WITHOUT the revision-4
/// `origin` columns on `operator_notices` and `transcript_rows`.
const TREE_V3_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS cloud_admission(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), app TEXT NOT NULL,
    schema_revision BLOB NOT NULL CHECK(typeof(schema_revision)='blob' AND length(schema_revision)=8),
    generation BLOB NOT NULL CHECK(typeof(generation)='blob' AND length(generation)=8))",
    // Coordinator-owned tables.
    "CREATE TABLE coordinator_tree(singleton INTEGER PRIMARY KEY CHECK(singleton=1),tree_id TEXT NOT NULL,deleted TEXT NOT NULL CHECK(deleted IN('no','yes')))",
    "CREATE TABLE tree_cell_chunks(owner TEXT NOT NULL,slot INTEGER NOT NULL,part INTEGER NOT NULL,bytes BLOB NOT NULL,PRIMARY KEY(owner,slot,part))",
    "CREATE TABLE tree_publication_owed(singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision BLOB NOT NULL, due_at INTEGER NOT NULL)",
    "CREATE TABLE tree_redelivery_failures(dst TEXT PRIMARY KEY, failures INTEGER NOT NULL) WITHOUT ROWID",
    // Object protocol kernel + timer tables (transport objects).
    "CREATE TABLE object_protocol_outbound(
        dst TEXT PRIMARY KEY, last_seq INTEGER NOT NULL, ack INTEGER NOT NULL,
        peer_revision INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE object_protocol_outbox(
        dst TEXT NOT NULL, seq INTEGER NOT NULL, msg_id TEXT NOT NULL, frame TEXT NOT NULL,
        PRIMARY KEY(dst,seq), UNIQUE(dst,msg_id)) WITHOUT ROWID",
    "CREATE TABLE object_protocol_settled(
        dst TEXT NOT NULL, seq INTEGER NOT NULL, msg_id TEXT NOT NULL,
        PRIMARY KEY(dst,seq), UNIQUE(dst,msg_id)) WITHOUT ROWID",
    "CREATE TABLE object_protocol_inbox(
        src TEXT PRIMARY KEY, last_seq INTEGER NOT NULL, ack INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE object_protocol_receipt(
        src TEXT NOT NULL, seq INTEGER NOT NULL, frame TEXT NOT NULL,
        PRIMARY KEY(src,seq)) WITHOUT ROWID",
    "CREATE TABLE object_protocol_timer(
            kind TEXT NOT NULL, key TEXT NOT NULL, generation BLOB NOT NULL,
            deadline INTEGER NOT NULL, seq INTEGER, PRIMARY KEY(kind,key)) WITHOUT ROWID",
    "CREATE INDEX object_protocol_timer_due
         ON object_protocol_timer(generation,deadline,kind,key)",
    // Agent-tree tables and indexes at revision 3.
    "CREATE TABLE agent_trees(tree_id TEXT PRIMARY KEY,root_agent_id TEXT NOT NULL,revision INTEGER NOT NULL CHECK(revision>0),host_generation INTEGER NOT NULL CHECK(host_generation>0),state TEXT NOT NULL CHECK(state IN('live','interrupted','restored_paused','tree_terminal','closed')),selected_tuple TEXT NOT NULL,launch_checkout TEXT NOT NULL,snapshot_json TEXT NOT NULL,current_epoch INTEGER NOT NULL CHECK(current_epoch>=0),forked_from TEXT CHECK(CASE WHEN typeof(forked_from)='blob' THEN 1 ELSE (forked_from IS NULL OR json_valid(forked_from)) END))",
    "CREATE TABLE agent_nodes(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,parent_agent_id TEXT,depth INTEGER NOT NULL CHECK(depth>=0 AND depth<=4),description TEXT NOT NULL,prompt TEXT NOT NULL,output_schema_json TEXT NOT NULL,schema_digest TEXT NOT NULL,template TEXT,tuple_id TEXT NOT NULL,account TEXT NOT NULL,effort TEXT,status TEXT NOT NULL CHECK(status IN('pending','running','paused','sealing','completed','interrupted','failed','closed','recovery_required')),workspace_id TEXT NOT NULL,tier TEXT NOT NULL CHECK(tier IN('read_only','execute','mutate')),attempt_id TEXT,path TEXT NOT NULL,branch TEXT,active_turn INTEGER NOT NULL CHECK(active_turn IN(0,1)),fold_order INTEGER CHECK(fold_order>=0),epoch_no INTEGER NOT NULL CHECK(epoch_no>=0),runner_id TEXT CHECK(runner_id IS NULL OR length(runner_id)>0),workspace_root TEXT,workspace_cwd TEXT,parent_composition TEXT,CHECK((workspace_root IS NULL)=(workspace_cwd IS NULL)),PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_grants(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,may_spawn INTEGER NOT NULL CHECK(may_spawn IN(0,1)),may_adopt INTEGER NOT NULL CHECK(may_adopt IN(0,1)),max_depth INTEGER NOT NULL CHECK(max_depth>=0 AND max_depth<=4),max_nodes INTEGER NOT NULL CHECK(max_nodes>=1 AND max_nodes<=65),max_children INTEGER NOT NULL CHECK(max_children>=1 AND max_children<=64),visible_ids TEXT NOT NULL,message_peers TEXT NOT NULL,managed_ids TEXT NOT NULL,interrupt_ids TEXT NOT NULL,close_ids TEXT NOT NULL,PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id))",
    "CREATE TABLE agent_operations(tree_id TEXT NOT NULL,operation_id TEXT NOT NULL,caller_agent_id TEXT NOT NULL,tool_name TEXT NOT NULL,canonical_request TEXT NOT NULL,request_digest TEXT NOT NULL,terminal_code TEXT,terminal_response TEXT,fold_anchor INTEGER CHECK(fold_anchor>=0),fold_order INTEGER CHECK(fold_order>=1),CHECK((fold_anchor IS NULL)=(fold_order IS NULL)),PRIMARY KEY(tree_id,operation_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_messages(tree_id TEXT NOT NULL,message_id TEXT NOT NULL,from_agent TEXT NOT NULL,to_agent TEXT NOT NULL,body TEXT NOT NULL,purpose TEXT NOT NULL CHECK(purpose IN('coordinate','finding','question','reply','followup','result')),priority TEXT NOT NULL CHECK(priority IN('deferred','urgent')),in_reply_to TEXT,disposition TEXT NOT NULL CHECK(disposition IN('started','queued','steered')),durable TEXT NOT NULL CHECK(durable IN('accepted','acknowledged','delivered','terminal')),PRIMARY KEY(tree_id,message_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_attempts(tree_id TEXT NOT NULL,attempt_id TEXT NOT NULL,agent_id TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN('running','submitted','completed','completed_without_submission','failed','cancelled','recovery_required','closed','blocked','adopted')),turn_id TEXT,submit_harness_nudge INTEGER NOT NULL CHECK(submit_harness_nudge>=0 AND submit_harness_nudge<=2),candidate_id TEXT,retry_of TEXT,request_key TEXT,started_at INTEGER NOT NULL CHECK(started_at>=0),ended_at INTEGER CHECK(ended_at IS NULL OR ended_at>=0),blocked_kind TEXT,blocked_account TEXT,blocked_resets_at INTEGER,failure_kind TEXT,failure_message TEXT,elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0),turns INTEGER NOT NULL CHECK(turns>=0),tool_calls INTEGER NOT NULL CHECK(tool_calls>=0),input_tokens INTEGER NOT NULL CHECK(input_tokens>=0),output_tokens INTEGER NOT NULL CHECK(output_tokens>=0),spawn_identity TEXT CHECK((request_key IS NULL) = (spawn_identity IS NULL)),output_schema_json TEXT NOT NULL,schema_digest TEXT NOT NULL,applied_terminal_read_seqs TEXT NOT NULL CHECK(CASE WHEN typeof(applied_terminal_read_seqs)='blob' THEN 1 ELSE (json_valid(applied_terminal_read_seqs) AND json_type(applied_terminal_read_seqs)='array') END),PRIMARY KEY(tree_id,attempt_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id))",
    "CREATE UNIQUE INDEX agent_attempts_request_key ON agent_attempts(tree_id,CASE typeof(request_key) WHEN 'blob' THEN CAST(json_extract(CAST(request_key AS TEXT),'$.digest') AS BLOB) ELSE request_key END) WHERE request_key IS NOT NULL",
    "CREATE TABLE agent_candidates(tree_id TEXT NOT NULL,candidate_id TEXT NOT NULL,workspace_id TEXT NOT NULL,producing_agent_id TEXT NOT NULL,producing_attempt_id TEXT NOT NULL,base_commit TEXT NOT NULL,base_content TEXT NOT NULL,base_change_id TEXT,commit_id TEXT NOT NULL,content TEXT NOT NULL,change_id TEXT,sealed_at INTEGER NOT NULL CHECK(sealed_at>=0),adopted_by TEXT,merged_at TEXT,target_before TEXT,kind TEXT NOT NULL CHECK(kind IN('work','conflict')),source_candidate_id TEXT,conflict_target TEXT,conflict_paths TEXT NOT NULL,resolves TEXT,adopted_via TEXT,PRIMARY KEY(tree_id,candidate_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_workspaces(tree_id TEXT NOT NULL,workspace_id TEXT NOT NULL,owner_agent_id TEXT NOT NULL,path TEXT NOT NULL,mode TEXT NOT NULL CHECK(mode IN('inherit','snapshot','fork')),status TEXT NOT NULL CHECK(status IN('active','adopting','discarding','clean_removed','adopted','discarded')),base_commit TEXT,base_content TEXT,base_change_id TEXT,generation INTEGER NOT NULL CHECK(generation>=0),adopter_agent_id TEXT CHECK(adopter_agent_id IS NULL OR status='adopting'),input_candidate_id TEXT,resolves TEXT,conflict_base TEXT,conflict_target TEXT,conflict_paths TEXT NOT NULL,PRIMARY KEY(tree_id,workspace_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_commands(tree_id TEXT NOT NULL,command_id TEXT NOT NULL,recipient_agent_id TEXT NOT NULL,attempt_id TEXT,kind TEXT NOT NULL CHECK(kind IN('root_batch','start','wake','mail_start','followup','corrective','resume')),canonical_text TEXT NOT NULL,message_ids TEXT NOT NULL,withdrawn INTEGER NOT NULL CHECK(withdrawn IN(0,1)),fact TEXT CHECK(fact IS NULL OR fact IN('accepted','rejected','returned')),turn_id TEXT CHECK(turn_id IS NULL OR fact IS NOT NULL),accepted_seq INTEGER CHECK(accepted_seq IS NULL OR accepted_seq>=1),PRIMARY KEY(tree_id,command_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_feed_cursors(tree_id TEXT NOT NULL,runtime_session_id TEXT NOT NULL,applied_seq INTEGER NOT NULL CHECK(applied_seq>=0),PRIMARY KEY(tree_id,runtime_session_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE INDEX agent_nodes_tree ON agent_nodes(tree_id,parent_agent_id,agent_id)",
    "CREATE TABLE child_conversations(id TEXT PRIMARY KEY,tree_id TEXT NOT NULL REFERENCES agent_trees(tree_id) ON DELETE CASCADE,agent_id TEXT NOT NULL,runtime_session TEXT NOT NULL,runtime_branch TEXT NOT NULL,locator TEXT NOT NULL,line_id TEXT CHECK(line_id IS NULL OR length(line_id)=36),predecessor_id TEXT REFERENCES child_conversations(id) DEFERRABLE INITIALLY DEFERRED,UNIQUE(tree_id,agent_id,runtime_session,runtime_branch),UNIQUE(tree_id,agent_id,id))",
    "CREATE TABLE node_session_heads(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,line_id TEXT UNIQUE CHECK(line_id IS NULL OR length(line_id)=36),root_locator TEXT,child_id TEXT,CHECK(root_locator IS NULL OR child_id IS NULL),CHECK(root_locator IS NOT NULL OR child_id IS NOT NULL OR line_id IS NOT NULL),PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id) ON DELETE CASCADE,FOREIGN KEY(tree_id,agent_id,child_id) REFERENCES child_conversations(tree_id,agent_id,id))",
    "CREATE TABLE agent_tree_epochs(tree_id TEXT NOT NULL,epoch_no INTEGER NOT NULL CHECK(epoch_no>=1),snapshot_json TEXT NOT NULL,digest TEXT NOT NULL,PRIMARY KEY(tree_id,epoch_no),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_tree_runner_ancestors(tree_id TEXT NOT NULL,runner_id TEXT NOT NULL CHECK(length(runner_id)>0),commits TEXT NOT NULL CHECK(CASE WHEN typeof(commits)='blob' THEN 1 ELSE (json_valid(commits) AND json_type(commits)='array') END),PRIMARY KEY(tree_id,runner_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    "CREATE TABLE agent_retired_children(tree_id TEXT NOT NULL REFERENCES agent_trees(tree_id) ON DELETE CASCADE,agent_id TEXT NOT NULL,summary TEXT NOT NULL CHECK(CASE WHEN typeof(summary)='blob' THEN 1 ELSE (json_valid(summary) AND length(CAST(summary AS BLOB))<=2097152) END),PRIMARY KEY(tree_id,agent_id))",
    // Product tables at revision 3 (NO `origin` column on operator_notices or transcript_rows).
    "CREATE TABLE conversation_ids(id TEXT PRIMARY KEY,role TEXT NOT NULL CHECK(role IN('root','child')))",
    "CREATE TABLE sessions(id TEXT PRIMARY KEY,revision INTEGER NOT NULL CHECK(revision>0),create_operation_id TEXT NOT NULL UNIQUE,workspace_root TEXT NOT NULL,workspace_identity TEXT NOT NULL,created_at INTEGER NOT NULL CHECK(created_at>=0),updated_at INTEGER NOT NULL CHECK(updated_at>=0),title TEXT,locator TEXT,composition TEXT NOT NULL CHECK(composition IN('direct','plakous-default','code-mode-js','code-mode-py')),node_tree_id TEXT NOT NULL CHECK(length(node_tree_id) BETWEEN 1 AND 128),node_agent_id TEXT NOT NULL CHECK(length(node_agent_id) BETWEEN 1 AND 128),runner_display TEXT CHECK(runner_display IS NULL OR json_valid(runner_display)),archived INTEGER NOT NULL CHECK(archived IN (0,1)))",
    "CREATE INDEX sessions_node ON sessions(node_tree_id,node_agent_id)",
    "CREATE TABLE identity_bindings(identity TEXT PRIMARY KEY,kind TEXT NOT NULL CHECK(kind IN('create','queue','delivery','command','workflow')),owner_session_id TEXT NOT NULL,binding_digest TEXT NOT NULL,terminal_disposition TEXT,terminal_outcome TEXT,CHECK((kind='create' AND terminal_disposition IS NULL AND terminal_outcome IS NULL) OR (kind='queue' AND ((terminal_disposition IS NULL AND terminal_outcome IS NULL) OR (terminal_disposition='consumed' AND terminal_outcome IS NOT NULL) OR (terminal_disposition='deleted' AND terminal_outcome IS NULL))) OR (kind IN('delivery','command') AND terminal_disposition IN('rejected','product_committed') AND terminal_outcome IS NULL) OR (kind='workflow' AND ((terminal_disposition IS NULL AND terminal_outcome IS NULL) OR (terminal_disposition='product_committed' AND terminal_outcome IS NOT NULL) OR (terminal_disposition IN('terminal_no_change','discarded') AND terminal_outcome IS NULL)))))",
    "CREATE TABLE submissions(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,command_id TEXT PRIMARY KEY,kind TEXT NOT NULL CHECK(kind IN('root_start','send_now_steer','host_wake')),queue_item_id TEXT NOT NULL,queue_revision INTEGER NOT NULL CHECK(queue_revision>0),target_turn_id TEXT,canonical_command TEXT NOT NULL,submitted_at_ms INTEGER NOT NULL CHECK(submitted_at_ms>=0),anchor INTEGER NOT NULL CHECK(anchor>=0))",
    "CREATE INDEX submissions_session ON submissions(session_id)",
    "CREATE TABLE operator_notices(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,notice_id TEXT NOT NULL,anchor INTEGER NOT NULL CHECK(anchor>=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),row TEXT NOT NULL CHECK(CASE WHEN typeof(row)='blob' THEN 1 ELSE (json_valid(row) AND json_type(row,'$.kind')='text') END),PRIMARY KEY(session_id,notice_id),UNIQUE(session_id,anchor,ordinal))",
    "CREATE TABLE host_intents(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,kind TEXT NOT NULL CHECK(kind IN('wake_suppression','pause_cause','interrupt_cause','continuation_decision')),anchor INTEGER NOT NULL CHECK(anchor>=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,kind,anchor,ordinal))",
    "CREATE TABLE projector_cursors(session_id TEXT PRIMARY KEY REFERENCES conversation_ids(id) ON DELETE CASCADE,runtime_session_id TEXT NOT NULL,applied_seq INTEGER NOT NULL CHECK(applied_seq>=0))",
    "CREATE TABLE session_views(session_id TEXT PRIMARY KEY REFERENCES conversation_ids(id) ON DELETE CASCADE,head_locator TEXT,root_turn_count INTEGER NOT NULL CHECK(root_turn_count>=0),tool_call_count INTEGER NOT NULL CHECK(tool_call_count>=0),compaction_count INTEGER NOT NULL CHECK(compaction_count>=0),state TEXT NOT NULL CHECK(CASE WHEN typeof(state)='blob' THEN 1 ELSE (json_valid(state) AND json_type(state,'$.calls') IS NULL AND json_type(state,'$.open_turns') IS NULL AND json_type(state,'$.processes') IS NULL) END))",
    "CREATE TABLE session_call_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,call_id TEXT NOT NULL,value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,call_id))",
    "CREATE TABLE session_open_turn_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,turn_id TEXT NOT NULL,value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,turn_id))",
    "CREATE TABLE session_process_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,process_id INTEGER NOT NULL CHECK(process_id>=0),value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,process_id))",
    "CREATE TABLE transcript_rows(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,anchor INTEGER NOT NULL CHECK(anchor>=0),lane INTEGER NOT NULL CHECK(lane=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),row TEXT NOT NULL CHECK(CASE WHEN typeof(row)='blob' THEN 1 ELSE (json_valid(row) AND json_type(row,'$.kind')='text') END),call_id TEXT,PRIMARY KEY(session_id,anchor,lane,ordinal))",
    "CREATE UNIQUE INDEX transcript_rows_call ON transcript_rows(session_id,call_id) WHERE call_id IS NOT NULL",
];

#[derive(Clone)]
struct SharedDb(Arc<NativeDatabase>);

impl Database for SharedDb {
    type Tx<'a>
        = NativeTransaction<'a>
    where
        Self: 'a;

    fn transaction<T, E: From<Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.0.transaction(operation)
    }
}

struct FailOnSqlDb {
    inner: Arc<NativeDatabase>,
    fail_on: &'static str,
}

struct FailOnSqlTx<'a, S: Sql> {
    inner: &'a S,
    fail_on: &'static str,
}

impl<S: Sql> Sql for FailOnSqlTx<'_, S> {
    fn run(&self, statement: &str, binds: &[Bind<'_>]) -> Result<usize, Error> {
        if statement.contains(self.fail_on) {
            return Err(Error::StorageFull);
        }
        self.inner.run(statement, binds)
    }

    fn query(&self, statement: &str, max_rows: usize) -> Result<QueryOutcome, Error> {
        self.inner.query(statement, max_rows)
    }

    fn visit(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        visit: impl FnMut(&Row) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.inner.visit(statement, binds, visit)
    }
}

impl Database for FailOnSqlDb {
    type Tx<'a>
        = FailOnSqlTx<'a, NativeTransaction<'a>>
    where
        Self: 'a;

    fn transaction<T, E: From<Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.inner.transaction(|tx| {
            let wrapped = FailOnSqlTx {
                inner: tx,
                fail_on: self.fail_on,
            };
            operation(&wrapped)
        })
    }
}

fn build_tree_v3_fixture(schema_revision: u64) -> Arc<NativeDatabase> {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    for ddl in TREE_V3_DDL {
        connection.execute_batch(ddl).unwrap();
    }
    let mut tree = ProductAgentTree::bootstrap_root_at(
        TREE_ID.to_owned(),
        TREE_ID.to_owned(),
        "openai:gpt-5".to_owned(),
        PathBuf::from("/work/repo"),
        "initial".to_owned(),
        NodePlacement::default(),
    )
    .unwrap();
    tree.revision = 5;

    let db = Arc::new(NativeDatabase::hosted(connection));
    let notice_row =
        json!({"kind": "notice", "scope": "conversation", "text": "v3 notice"}).to_string();
    let transcript_row = json!({"kind": "user", "text": "hello from v3"}).to_string();
    db.transaction::<_, TreeStoreError>(|tx| {
        tx.run(
            "INSERT INTO cloud_admission VALUES(1,?1,?2,?3)",
            &[Bind::Text(APP), Bind::U64(schema_revision), Bind::U64(1)],
        )?;
        tx.run(
            "INSERT INTO coordinator_tree VALUES(1,?1,'no')",
            &[Bind::Text(TREE_ID)],
        )?;
        write_tree(tx, None, &tree)?;
        tx.run(
            "INSERT INTO conversation_ids VALUES(?1,'root')",
            &[Bind::Text(TREE_ID)],
        )?;
        tx.run(
            "INSERT INTO sessions VALUES(?1,1,'root-create','/work/repo','/work/repo',10,20,NULL,NULL,'direct',?1,?1,NULL,0)",
            &[Bind::Text(TREE_ID)],
        )?;
        // Revision-3 5-column insert (no `origin` column yet).
        tx.run(
            "INSERT INTO operator_notices VALUES(?1,'n-v3',1,0,?2)",
            &[Bind::Text(TREE_ID), Bind::Text(&notice_row)],
        )?;
        // Revision-3 6-column insert (no `origin` column yet).
        tx.run(
            "INSERT INTO transcript_rows VALUES(?1,1,0,0,?2,NULL)",
            &[Bind::Text(TREE_ID), Bind::Text(&transcript_row)],
        )?;
        tx.run(
            "INSERT INTO tree_redelivery_failures VALUES('home',2)",
            &[],
        )?;
        Ok(())
    })
    .unwrap();
    db
}

fn open_tree<D: Database + Send + Sync>(
    db: D,
    now: i64,
) -> Result<(DoTreeStore<D>, Object), TreeStoreError> {
    let tables: Vec<&str> = Object::tables().collect();
    DoTreeStore::open_with(
        TREE_ID.to_owned(),
        db,
        &tables,
        |tx, step| Ok(Object::schema(tx, step)?),
        |tx, admission| {
            Ok(Object::attach(
                tx,
                format!("tree:{TREE_ID}"),
                admission.clone(),
                RevisionCodec::initial(1),
                now,
            )?)
        },
    )
}

fn has_column(db: &NativeDatabase, table: &str, column: &str) -> bool {
    db.transaction::<_, Error>(|tx| {
        let mut found = false;
        tx.visit(
            &format!("SELECT name FROM pragma_table_info('{table}')"),
            &[],
            |row| {
                if row.text(0)? == column {
                    found = true;
                }
                Ok(())
            },
        )?;
        Ok(found)
    })
    .unwrap()
}

fn snapshot(db: &NativeDatabase) -> Vec<String> {
    db.transaction::<_, Error>(|tx| {
        let mut out = Vec::new();
        tx.visit(
            "SELECT type, name, coalesce(sql, '') FROM sqlite_schema
             WHERE substr(name,1,7)<>'sqlite_' ORDER BY type, name",
            &[],
            |row| {
                out.push(format!(
                    "schema|{}|{}|{}",
                    row.text(0)?,
                    row.text(1)?,
                    row.text(2)?
                ));
                Ok(())
            },
        )?;
        tx.visit(
            "SELECT app, hex(schema_revision), hex(generation) FROM cloud_admission",
            &[],
            |row| {
                out.push(format!(
                    "admission|{}|{}|{}",
                    row.text(0)?,
                    row.text(1)?,
                    row.text(2)?
                ));
                Ok(())
            },
        )?;
        tx.visit(
            "SELECT tree_id, deleted FROM coordinator_tree ORDER BY singleton",
            &[],
            |row| {
                out.push(format!("coord|{}|{}", row.text(0)?, row.text(1)?));
                Ok(())
            },
        )?;
        tx.visit(
            concat!(
                "SELECT tree_id, ",
                sql_i64!("revision"),
                ", state FROM agent_trees ORDER BY tree_id"
            ),
            &[],
            |row| {
                out.push(format!(
                    "tree|{}|{}|{}",
                    row.text(0)?,
                    row.i64(1)?,
                    row.text(2)?
                ));
                Ok(())
            },
        )?;
        tx.visit(
            "SELECT session_id, notice_id, row FROM operator_notices ORDER BY notice_id",
            &[],
            |row| {
                out.push(format!(
                    "notice|{}|{}|{}",
                    row.text(0)?,
                    row.text(1)?,
                    row.text(2)?
                ));
                Ok(())
            },
        )?;
        tx.visit(
            "SELECT session_id, row FROM transcript_rows ORDER BY anchor, ordinal",
            &[],
            |row| {
                out.push(format!("transcript|{}|{}", row.text(0)?, row.text(1)?));
                Ok(())
            },
        )?;
        Ok(out)
    })
    .unwrap()
}

#[test]
fn tree_floor_constants_pin_sqlite_only_cut() {
    assert_eq!(OLDEST_REVISION, 3);
    assert_eq!(WRITE_REVISION, 4);
    assert_eq!(READABLE_REVISION, 4);
}

#[test]
fn tree_rev3_golden_fixture_migrates_atomically_to_rev4_preserving_state() {
    let db = build_tree_v3_fixture(3);
    for table in ORIGIN_TABLES {
        assert!(!has_column(&db, table, "origin"));
    }

    let (store, object) = open_tree(SharedDb(Arc::clone(&db)), 1_000).unwrap();
    assert_eq!(store.tree_id(), TREE_ID);
    assert_eq!(store.schema_revision(), 4);
    assert_eq!(store.generation(), 2);
    assert_eq!(object.generation(), 2);

    for table in ORIGIN_TABLES {
        assert!(
            has_column(&db, table, "origin"),
            "missing origin on {table}"
        );
    }

    // Existing tree state survived intact.
    let loaded = store.load(TREE_ID).unwrap().unwrap();
    assert_eq!(loaded.rows().tree_id, TREE_ID);
    assert_eq!(loaded.rows().revision, 5);
    assert!(loaded.rows().nodes().contains_key(TREE_ID));
    assert!(loaded.rows().grants().contains_key(TREE_ID));
    assert!(!loaded.rows().workspaces().is_empty());

    // Pre-existing notices, transcript rows, and redelivery counts survived with NULL origin.
    store
        .read_with(|tx| {
            let notice = tx
                .optional(
                    "SELECT row, origin FROM operator_notices WHERE notice_id='n-v3'",
                    &[],
                    |row| Ok((row.text(0)?.to_owned(), row.is_null(1)?)),
                )?
                .unwrap();
            assert!(notice.0.contains("v3 notice"));
            assert!(notice.1, "migrated notice origin must default to NULL");

            let transcript = tx
                .optional(
                    "SELECT row, origin FROM transcript_rows WHERE anchor=1 AND ordinal=0",
                    &[],
                    |row| Ok((row.text(0)?.to_owned(), row.is_null(1)?)),
                )?
                .unwrap();
            assert!(transcript.0.contains("hello from v3"));
            assert!(
                transcript.1,
                "migrated transcript origin must default to NULL"
            );

            let failures = tx
                .optional(
                    concat!(
                        "SELECT ",
                        sql_i64!("failures"),
                        " FROM tree_redelivery_failures WHERE dst='home'"
                    ),
                    &[],
                    |row| row.i64(0),
                )?
                .unwrap();
            assert_eq!(failures, 2);
            Ok(())
        })
        .unwrap();

    // A subsequent open stays at revision 4 and advances generation idempotently.
    let (reopened, _) = open_tree(SharedDb(Arc::clone(&db)), 2_000).unwrap();
    assert_eq!((reopened.schema_revision(), reopened.generation()), (4, 3));
}

#[test]
fn tree_rev3_migration_rolls_back_atomically_on_mid_migration_failure() {
    let db = build_tree_v3_fixture(3);
    let before = snapshot(&db);

    // Fail on the second `ALTER TABLE` after `operator_notices` already added `origin`.
    let faulty = FailOnSqlDb {
        inner: Arc::clone(&db),
        fail_on: "ALTER TABLE transcript_rows ADD COLUMN origin TEXT",
    };
    let Err(error) = open_tree(faulty, 1_000) else {
        panic!("mid-migration fault must fail DoTreeStore::open_with");
    };
    assert_eq!(error.kind, TreeStoreErrorKind::StorageFull);
    for table in ORIGIN_TABLES {
        assert!(
            !has_column(&db, table, "origin"),
            "{table} must roll back origin column"
        );
    }
    assert_eq!(snapshot(&db), before);

    // Without the fault, the same rev-3 fixture migrates cleanly to rev 4.
    let (store, _) = open_tree(SharedDb(Arc::clone(&db)), 1_500).unwrap();
    assert_eq!((store.schema_revision(), store.generation()), (4, 2));
}

#[test]
fn tree_refuses_revisions_below_cut_floor_and_above_readable_unchanged() {
    for older in [2, 1] {
        let db = build_tree_v3_fixture(older);
        let before = snapshot(&db);
        let Err(error) = open_tree(SharedDb(Arc::clone(&db)), 1_000) else {
            panic!("revision {older} tree must be refused");
        };
        assert_eq!(
            error.kind,
            TreeStoreErrorKind::OlderRevision {
                stored: older,
                supported: 3,
            }
        );
        assert_eq!(
            error.detail,
            format!(
                "this tree's storage is at revision {older}, older than revision 3, the oldest \
                 this build reads; the session must be deleted"
            )
        );
        assert_eq!(snapshot(&db), before, "revision {older} mutated database");
    }

    let newer_db = build_tree_v3_fixture(5);
    let before = snapshot(&newer_db);
    let Err(error) = open_tree(SharedDb(Arc::clone(&newer_db)), 1_000) else {
        panic!("revision 5 tree must be refused as newer");
    };
    assert_eq!(
        error.kind,
        TreeStoreErrorKind::NewerRevision {
            stored: 5,
            readable: 4,
        }
    );
    assert_eq!(snapshot(&newer_db), before);
}
