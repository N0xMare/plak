//! The Tree object's tables and indexes, in creation order, exactly as
//! SQLite stores their DDL. Admission creates them on a fresh object and
//! refuses an object whose catalog differs by one byte.
//!
//! A JSON column's CHECK admits a BLOB too: a value over the cell limit is
//! stored as a chunk reference, and the application codec still validates
//! the decoded JSON. A chunked `request_key` is indexed by its content
//! digest, with a distinct storage class so no inline text can collide with
//! a digest.

use std::borrow::Cow;

/// The tables that gain the column `origin` at revision 4.
pub(super) const ORIGIN_TABLES: [&str; 2] = ["operator_notices", "transcript_rows"];

/// The DDL of `object` in a store at `revision`. SQLite keeps an added column
/// ahead of the table's constraints.
pub(super) fn at_revision(object: &(&str, &'static str), revision: u64) -> Cow<'static, str> {
    let (name, ddl) = *object;
    if revision < 4 || !ORIGIN_TABLES.contains(&name) {
        return Cow::Borrowed(ddl);
    }
    Cow::Owned(ddl.replacen(",PRIMARY KEY(", ", origin TEXT,PRIMARY KEY(", 1))
}

/// Agent-tree tables and indexes, as revision 3 has them.
pub(super) const TREE_OBJECTS: &[(&str, &str)] = &[
    (
        "agent_trees",
        "CREATE TABLE agent_trees(tree_id TEXT PRIMARY KEY,root_agent_id TEXT NOT NULL,revision INTEGER NOT NULL CHECK(revision>0),host_generation INTEGER NOT NULL CHECK(host_generation>0),state TEXT NOT NULL CHECK(state IN('live','interrupted','restored_paused','tree_terminal','closed')),selected_tuple TEXT NOT NULL,launch_checkout TEXT NOT NULL,snapshot_json TEXT NOT NULL,current_epoch INTEGER NOT NULL CHECK(current_epoch>=0),forked_from TEXT CHECK(CASE WHEN typeof(forked_from)='blob' THEN 1 ELSE (forked_from IS NULL OR json_valid(forked_from)) END))",
    ),
    (
        "agent_nodes",
        "CREATE TABLE agent_nodes(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,parent_agent_id TEXT,depth INTEGER NOT NULL CHECK(depth>=0 AND depth<=4),description TEXT NOT NULL,prompt TEXT NOT NULL,output_schema_json TEXT NOT NULL,schema_digest TEXT NOT NULL,template TEXT,tuple_id TEXT NOT NULL,account TEXT NOT NULL,effort TEXT,status TEXT NOT NULL CHECK(status IN('pending','running','paused','sealing','completed','interrupted','failed','closed','recovery_required')),workspace_id TEXT NOT NULL,tier TEXT NOT NULL CHECK(tier IN('read_only','execute','mutate')),attempt_id TEXT,path TEXT NOT NULL,branch TEXT,active_turn INTEGER NOT NULL CHECK(active_turn IN(0,1)),fold_order INTEGER CHECK(fold_order>=0),epoch_no INTEGER NOT NULL CHECK(epoch_no>=0),runner_id TEXT CHECK(runner_id IS NULL OR length(runner_id)>0),workspace_root TEXT,workspace_cwd TEXT,parent_composition TEXT,CHECK((workspace_root IS NULL)=(workspace_cwd IS NULL)),PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_grants",
        "CREATE TABLE agent_grants(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,may_spawn INTEGER NOT NULL CHECK(may_spawn IN(0,1)),may_adopt INTEGER NOT NULL CHECK(may_adopt IN(0,1)),max_depth INTEGER NOT NULL CHECK(max_depth>=0 AND max_depth<=4),max_nodes INTEGER NOT NULL CHECK(max_nodes>=1 AND max_nodes<=65),max_children INTEGER NOT NULL CHECK(max_children>=1 AND max_children<=64),visible_ids TEXT NOT NULL,message_peers TEXT NOT NULL,managed_ids TEXT NOT NULL,interrupt_ids TEXT NOT NULL,close_ids TEXT NOT NULL,PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id))",
    ),
    (
        "agent_operations",
        "CREATE TABLE agent_operations(tree_id TEXT NOT NULL,operation_id TEXT NOT NULL,caller_agent_id TEXT NOT NULL,tool_name TEXT NOT NULL,canonical_request TEXT NOT NULL,request_digest TEXT NOT NULL,terminal_code TEXT,terminal_response TEXT,fold_anchor INTEGER CHECK(fold_anchor>=0),fold_order INTEGER CHECK(fold_order>=1),CHECK((fold_anchor IS NULL)=(fold_order IS NULL)),PRIMARY KEY(tree_id,operation_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_messages",
        "CREATE TABLE agent_messages(tree_id TEXT NOT NULL,message_id TEXT NOT NULL,from_agent TEXT NOT NULL,to_agent TEXT NOT NULL,body TEXT NOT NULL,purpose TEXT NOT NULL CHECK(purpose IN('coordinate','finding','question','reply','followup','result')),priority TEXT NOT NULL CHECK(priority IN('deferred','urgent')),in_reply_to TEXT,disposition TEXT NOT NULL CHECK(disposition IN('started','queued','steered')),durable TEXT NOT NULL CHECK(durable IN('accepted','acknowledged','delivered','terminal')),PRIMARY KEY(tree_id,message_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_attempts",
        "CREATE TABLE agent_attempts(tree_id TEXT NOT NULL,attempt_id TEXT NOT NULL,agent_id TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN('running','submitted','completed','completed_without_submission','failed','cancelled','recovery_required','closed','blocked','adopted')),turn_id TEXT,submit_harness_nudge INTEGER NOT NULL CHECK(submit_harness_nudge>=0 AND submit_harness_nudge<=2),candidate_id TEXT,retry_of TEXT,request_key TEXT,started_at INTEGER NOT NULL CHECK(started_at>=0),ended_at INTEGER CHECK(ended_at IS NULL OR ended_at>=0),blocked_kind TEXT,blocked_account TEXT,blocked_resets_at INTEGER,failure_kind TEXT,failure_message TEXT,elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0),turns INTEGER NOT NULL CHECK(turns>=0),tool_calls INTEGER NOT NULL CHECK(tool_calls>=0),input_tokens INTEGER NOT NULL CHECK(input_tokens>=0),output_tokens INTEGER NOT NULL CHECK(output_tokens>=0),spawn_identity TEXT CHECK((request_key IS NULL) = (spawn_identity IS NULL)),output_schema_json TEXT NOT NULL,schema_digest TEXT NOT NULL,applied_terminal_read_seqs TEXT NOT NULL CHECK(CASE WHEN typeof(applied_terminal_read_seqs)='blob' THEN 1 ELSE (json_valid(applied_terminal_read_seqs) AND json_type(applied_terminal_read_seqs)='array') END),PRIMARY KEY(tree_id,attempt_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id))",
    ),
    (
        "agent_attempts_request_key",
        "CREATE UNIQUE INDEX agent_attempts_request_key ON agent_attempts(tree_id,CASE typeof(request_key) WHEN 'blob' THEN CAST(json_extract(CAST(request_key AS TEXT),'$.digest') AS BLOB) ELSE request_key END) WHERE request_key IS NOT NULL",
    ),
    (
        "agent_candidates",
        "CREATE TABLE agent_candidates(tree_id TEXT NOT NULL,candidate_id TEXT NOT NULL,workspace_id TEXT NOT NULL,producing_agent_id TEXT NOT NULL,producing_attempt_id TEXT NOT NULL,base_commit TEXT NOT NULL,base_content TEXT NOT NULL,base_change_id TEXT,commit_id TEXT NOT NULL,content TEXT NOT NULL,change_id TEXT,sealed_at INTEGER NOT NULL CHECK(sealed_at>=0),adopted_by TEXT,merged_at TEXT,target_before TEXT,kind TEXT NOT NULL CHECK(kind IN('work','conflict')),source_candidate_id TEXT,conflict_target TEXT,conflict_paths TEXT NOT NULL,resolves TEXT,adopted_via TEXT,PRIMARY KEY(tree_id,candidate_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_workspaces",
        "CREATE TABLE agent_workspaces(tree_id TEXT NOT NULL,workspace_id TEXT NOT NULL,owner_agent_id TEXT NOT NULL,path TEXT NOT NULL,mode TEXT NOT NULL CHECK(mode IN('inherit','snapshot','fork')),status TEXT NOT NULL CHECK(status IN('active','adopting','discarding','clean_removed','adopted','discarded')),base_commit TEXT,base_content TEXT,base_change_id TEXT,generation INTEGER NOT NULL CHECK(generation>=0),adopter_agent_id TEXT CHECK(adopter_agent_id IS NULL OR status='adopting'),input_candidate_id TEXT,resolves TEXT,conflict_base TEXT,conflict_target TEXT,conflict_paths TEXT NOT NULL,PRIMARY KEY(tree_id,workspace_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_commands",
        "CREATE TABLE agent_commands(tree_id TEXT NOT NULL,command_id TEXT NOT NULL,recipient_agent_id TEXT NOT NULL,attempt_id TEXT,kind TEXT NOT NULL CHECK(kind IN('root_batch','start','wake','mail_start','followup','corrective','resume')),canonical_text TEXT NOT NULL,message_ids TEXT NOT NULL,withdrawn INTEGER NOT NULL CHECK(withdrawn IN(0,1)),fact TEXT CHECK(fact IS NULL OR fact IN('accepted','rejected','returned')),turn_id TEXT CHECK(turn_id IS NULL OR fact IS NOT NULL),accepted_seq INTEGER CHECK(accepted_seq IS NULL OR accepted_seq>=1),PRIMARY KEY(tree_id,command_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_feed_cursors",
        "CREATE TABLE agent_feed_cursors(tree_id TEXT NOT NULL,runtime_session_id TEXT NOT NULL,applied_seq INTEGER NOT NULL CHECK(applied_seq>=0),PRIMARY KEY(tree_id,runtime_session_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_nodes_tree",
        "CREATE INDEX agent_nodes_tree ON agent_nodes(tree_id,parent_agent_id,agent_id)",
    ),
    (
        "child_conversations",
        "CREATE TABLE child_conversations(id TEXT PRIMARY KEY,tree_id TEXT NOT NULL REFERENCES agent_trees(tree_id) ON DELETE CASCADE,agent_id TEXT NOT NULL,runtime_session TEXT NOT NULL,runtime_branch TEXT NOT NULL,locator TEXT NOT NULL,line_id TEXT CHECK(line_id IS NULL OR length(line_id)=36),predecessor_id TEXT REFERENCES child_conversations(id) DEFERRABLE INITIALLY DEFERRED,UNIQUE(tree_id,agent_id,runtime_session,runtime_branch),UNIQUE(tree_id,agent_id,id))",
    ),
    (
        "node_session_heads",
        "CREATE TABLE node_session_heads(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,line_id TEXT UNIQUE CHECK(line_id IS NULL OR length(line_id)=36),root_locator TEXT,child_id TEXT,CHECK(root_locator IS NULL OR child_id IS NULL),CHECK(root_locator IS NOT NULL OR child_id IS NOT NULL OR line_id IS NOT NULL),PRIMARY KEY(tree_id,agent_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id) ON DELETE CASCADE,FOREIGN KEY(tree_id,agent_id,child_id) REFERENCES child_conversations(tree_id,agent_id,id))",
    ),
    (
        "agent_tree_epochs",
        "CREATE TABLE agent_tree_epochs(tree_id TEXT NOT NULL,epoch_no INTEGER NOT NULL CHECK(epoch_no>=1),snapshot_json TEXT NOT NULL,digest TEXT NOT NULL,PRIMARY KEY(tree_id,epoch_no),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_tree_runner_ancestors",
        "CREATE TABLE agent_tree_runner_ancestors(tree_id TEXT NOT NULL,runner_id TEXT NOT NULL CHECK(length(runner_id)>0),commits TEXT NOT NULL CHECK(CASE WHEN typeof(commits)='blob' THEN 1 ELSE (json_valid(commits) AND json_type(commits)='array') END),PRIMARY KEY(tree_id,runner_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_retired_children",
        "CREATE TABLE agent_retired_children(tree_id TEXT NOT NULL REFERENCES agent_trees(tree_id) ON DELETE CASCADE,agent_id TEXT NOT NULL,summary TEXT NOT NULL CHECK(CASE WHEN typeof(summary)='blob' THEN 1 ELSE (json_valid(summary) AND length(CAST(summary AS BLOB))<=2097152) END),PRIMARY KEY(tree_id,agent_id))",
    ),
];

/// Product session tables and indexes.
pub(super) const PRODUCT_OBJECTS: &[(&str, &str)] = &[
    (
        "conversation_ids",
        "CREATE TABLE conversation_ids(id TEXT PRIMARY KEY,role TEXT NOT NULL CHECK(role IN('root','child')))",
    ),
    (
        "sessions",
        "CREATE TABLE sessions(id TEXT PRIMARY KEY,revision INTEGER NOT NULL CHECK(revision>0),create_operation_id TEXT NOT NULL UNIQUE,workspace_root TEXT NOT NULL,workspace_identity TEXT NOT NULL,created_at INTEGER NOT NULL CHECK(created_at>=0),updated_at INTEGER NOT NULL CHECK(updated_at>=0),title TEXT,locator TEXT,composition TEXT NOT NULL CHECK(composition IN('direct','plakous-default','code-mode-js','code-mode-py')),node_tree_id TEXT NOT NULL CHECK(length(node_tree_id) BETWEEN 1 AND 128),node_agent_id TEXT NOT NULL CHECK(length(node_agent_id) BETWEEN 1 AND 128),runner_display TEXT CHECK(runner_display IS NULL OR json_valid(runner_display)),archived INTEGER NOT NULL CHECK(archived IN (0,1)))",
    ),
    (
        "sessions_node",
        "CREATE INDEX sessions_node ON sessions(node_tree_id,node_agent_id)",
    ),
    (
        "identity_bindings",
        "CREATE TABLE identity_bindings(identity TEXT PRIMARY KEY,kind TEXT NOT NULL CHECK(kind IN('create','queue','delivery','command','workflow')),owner_session_id TEXT NOT NULL,binding_digest TEXT NOT NULL,terminal_disposition TEXT,terminal_outcome TEXT,CHECK((kind='create' AND terminal_disposition IS NULL AND terminal_outcome IS NULL) OR (kind='queue' AND ((terminal_disposition IS NULL AND terminal_outcome IS NULL) OR (terminal_disposition='consumed' AND terminal_outcome IS NOT NULL) OR (terminal_disposition='deleted' AND terminal_outcome IS NULL))) OR (kind IN('delivery','command') AND terminal_disposition IN('rejected','product_committed') AND terminal_outcome IS NULL) OR (kind='workflow' AND ((terminal_disposition IS NULL AND terminal_outcome IS NULL) OR (terminal_disposition='product_committed' AND terminal_outcome IS NOT NULL) OR (terminal_disposition IN('terminal_no_change','discarded') AND terminal_outcome IS NULL)))))",
    ),
    (
        "submissions",
        "CREATE TABLE submissions(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,command_id TEXT PRIMARY KEY,kind TEXT NOT NULL CHECK(kind IN('root_start','send_now_steer','host_wake')),queue_item_id TEXT NOT NULL,queue_revision INTEGER NOT NULL CHECK(queue_revision>0),target_turn_id TEXT,canonical_command TEXT NOT NULL,submitted_at_ms INTEGER NOT NULL CHECK(submitted_at_ms>=0),anchor INTEGER NOT NULL CHECK(anchor>=0))",
    ),
    (
        "submissions_session",
        "CREATE INDEX submissions_session ON submissions(session_id)",
    ),
    (
        "operator_notices",
        "CREATE TABLE operator_notices(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,notice_id TEXT NOT NULL,anchor INTEGER NOT NULL CHECK(anchor>=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),row TEXT NOT NULL CHECK(CASE WHEN typeof(row)='blob' THEN 1 ELSE (json_valid(row) AND json_type(row,'$.kind')='text') END),PRIMARY KEY(session_id,notice_id),UNIQUE(session_id,anchor,ordinal))",
    ),
    (
        "host_intents",
        "CREATE TABLE host_intents(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,kind TEXT NOT NULL CHECK(kind IN('wake_suppression','pause_cause','interrupt_cause','continuation_decision')),anchor INTEGER NOT NULL CHECK(anchor>=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,kind,anchor,ordinal))",
    ),
    (
        "projector_cursors",
        "CREATE TABLE projector_cursors(session_id TEXT PRIMARY KEY REFERENCES conversation_ids(id) ON DELETE CASCADE,runtime_session_id TEXT NOT NULL,applied_seq INTEGER NOT NULL CHECK(applied_seq>=0))",
    ),
    (
        "session_views",
        "CREATE TABLE session_views(session_id TEXT PRIMARY KEY REFERENCES conversation_ids(id) ON DELETE CASCADE,head_locator TEXT,root_turn_count INTEGER NOT NULL CHECK(root_turn_count>=0),tool_call_count INTEGER NOT NULL CHECK(tool_call_count>=0),compaction_count INTEGER NOT NULL CHECK(compaction_count>=0),state TEXT NOT NULL CHECK(CASE WHEN typeof(state)='blob' THEN 1 ELSE (json_valid(state) AND json_type(state,'$.calls') IS NULL AND json_type(state,'$.open_turns') IS NULL AND json_type(state,'$.processes') IS NULL) END))",
    ),
    (
        "session_call_views",
        "CREATE TABLE session_call_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,call_id TEXT NOT NULL,value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,call_id))",
    ),
    (
        "session_open_turn_views",
        "CREATE TABLE session_open_turn_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,turn_id TEXT NOT NULL,value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,turn_id))",
    ),
    (
        "session_process_views",
        "CREATE TABLE session_process_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,process_id INTEGER NOT NULL CHECK(process_id>=0),value TEXT NOT NULL CHECK(CASE WHEN typeof(value)='blob' THEN 1 ELSE (json_valid(value)) END),PRIMARY KEY(session_id,process_id))",
    ),
    (
        "transcript_rows",
        "CREATE TABLE transcript_rows(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,anchor INTEGER NOT NULL CHECK(anchor>=0),lane INTEGER NOT NULL CHECK(lane=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),row TEXT NOT NULL CHECK(CASE WHEN typeof(row)='blob' THEN 1 ELSE (json_valid(row) AND json_type(row,'$.kind')='text') END),call_id TEXT,PRIMARY KEY(session_id,anchor,lane,ordinal))",
    ),
    (
        "transcript_rows_call",
        "CREATE UNIQUE INDEX transcript_rows_call ON transcript_rows(session_id,call_id) WHERE call_id IS NOT NULL",
    ),
];
