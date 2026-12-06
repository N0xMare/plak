//! Exact SQLite shape shared by the product session and agent-tree ports.

#[cfg(not(target_arch = "wasm32"))]
use super::admission::Schema;

pub(super) const COORDINATOR_PRODUCT_OBJECTS: &[&str] = &[
    "conversation_ids",
    "sessions",
    "sessions_node",
    "identity_bindings",
    "submissions",
    "submissions_session",
    "workflow_requests",
    "workflow_requests_session",
    "operator_notices",
    "host_intents",
    "projector_cursors",
    "session_views",
    "session_call_views",
    "session_open_turn_views",
    "session_process_views",
    "transcript_rows",
    "transcript_rows_call",
];

/// The product component of the native state key.
#[cfg(not(target_arch = "wasm32"))]
pub const GENERATION: i64 = 40;

/// Base objects in creation and fingerprint order.
pub const SCHEMA_OBJECTS: &[(&str, &str)] = &[
    (
        "product_schema",
        "CREATE TABLE product_schema(singleton INTEGER PRIMARY KEY CHECK(singleton=1),instance_id TEXT NOT NULL UNIQUE,fingerprint TEXT NOT NULL)",
    ),
    (
        "conversation_ids",
        "CREATE TABLE conversation_ids(id TEXT PRIMARY KEY,role TEXT NOT NULL CHECK(role IN('root','child')))",
    ),
    (
        "sessions",
        "CREATE TABLE sessions(id TEXT PRIMARY KEY,revision INTEGER NOT NULL CHECK(revision>0),create_operation_id TEXT NOT NULL UNIQUE,workspace_root TEXT NOT NULL,workspace_identity TEXT NOT NULL,created_at INTEGER NOT NULL CHECK(created_at>=0),updated_at INTEGER NOT NULL CHECK(updated_at>=0),account TEXT,model TEXT,effort TEXT,title TEXT,source_session_id TEXT,source_operation_id TEXT,locator TEXT, composition TEXT NOT NULL DEFAULT 'plakous-default' CHECK(composition IN('direct','plakous-default','native-ptc','js-ptc','py-ptc','py-sdk')), target_selection TEXT NOT NULL DEFAULT '\"native\"', frozen_tools TEXT CHECK(frozen_tools IS NULL OR json_valid(frozen_tools)), carry_intent TEXT CHECK(carry_intent IS NULL OR (json_valid(carry_intent) AND locator IS NULL)), node_tree_id TEXT NOT NULL CHECK(length(node_tree_id) BETWEEN 1 AND 128), node_agent_id TEXT NOT NULL CHECK(length(node_agent_id) BETWEEN 1 AND 128), root_profile TEXT CHECK(root_profile IS NULL OR json_valid(root_profile)), runner_display TEXT CHECK(runner_display IS NULL OR json_valid(runner_display)), title_override TEXT, archived INTEGER NOT NULL CHECK(archived IN (0,1)), account_choices TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(account_choices) AND json_type(account_choices)='object'))",
    ),
    (
        "sessions_workspace_updated",
        "CREATE INDEX sessions_workspace_updated ON sessions(workspace_identity,updated_at DESC,id)",
    ),
    (
        "sessions_carry_source",
        "CREATE INDEX sessions_carry_source ON sessions(source_session_id,source_operation_id)",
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
        "session_move_seeds",
        "CREATE TABLE session_move_seeds(session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,operation TEXT NOT NULL,capsule_digest TEXT NOT NULL CHECK(length(capsule_digest)=64),seed_digest TEXT NOT NULL CHECK(length(seed_digest)=64),seed TEXT NOT NULL CHECK(json_valid(seed)))",
    ),
    (
        "queue_items",
        "CREATE TABLE queue_items(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,item_id TEXT PRIMARY KEY,revision INTEGER NOT NULL CHECK(revision>0),position INTEGER NOT NULL CHECK(position>=0),text TEXT NOT NULL,submitted_at INTEGER NOT NULL CHECK(submitted_at>=0),UNIQUE(session_id,position))",
    ),
    (
        "queue_attachments",
        "CREATE TABLE queue_attachments(item_id TEXT NOT NULL REFERENCES queue_items(item_id) ON DELETE CASCADE,ordinal INTEGER NOT NULL CHECK(ordinal>=0),name TEXT NOT NULL,media_type TEXT NOT NULL,bytes BLOB NOT NULL,PRIMARY KEY(item_id,ordinal))",
    ),
    (
        "prompt_history",
        "CREATE TABLE prompt_history(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,position INTEGER NOT NULL CHECK(position>=0),prompt TEXT NOT NULL,PRIMARY KEY(session_id,position))",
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
        "workflow_requests",
        "CREATE TABLE workflow_requests(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,operation_id TEXT PRIMARY KEY,source_locator TEXT NOT NULL,kind TEXT NOT NULL CHECK(kind IN('compact','new','fork','rebind','switch')),compact_reason TEXT,selection TEXT,anchor INTEGER NOT NULL CHECK(anchor>=0))",
    ),
    (
        "workflow_requests_session",
        "CREATE INDEX workflow_requests_session ON workflow_requests(session_id)",
    ),
    (
        "operator_notices",
        "CREATE TABLE operator_notices(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,notice_id TEXT NOT NULL,anchor INTEGER NOT NULL CHECK(anchor>=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),row TEXT NOT NULL CHECK(json_valid(row) AND json_type(row,'$.kind')='text'),PRIMARY KEY(session_id,notice_id),UNIQUE(session_id,anchor,ordinal))",
    ),
    (
        "host_intents",
        "CREATE TABLE host_intents(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,kind TEXT NOT NULL CHECK(kind IN('wake_suppression','pause_cause','interrupt_cause','continuation_decision')),anchor INTEGER NOT NULL CHECK(anchor>=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),value TEXT NOT NULL CHECK(json_valid(value)),PRIMARY KEY(session_id,kind,anchor,ordinal))",
    ),
    (
        "projector_cursors",
        "CREATE TABLE projector_cursors(session_id TEXT PRIMARY KEY REFERENCES conversation_ids(id) ON DELETE CASCADE,runtime_session_id TEXT NOT NULL,applied_seq INTEGER NOT NULL CHECK(applied_seq>=0))",
    ),
    (
        "session_views",
        "CREATE TABLE session_views(session_id TEXT PRIMARY KEY REFERENCES conversation_ids(id) ON DELETE CASCADE,head_locator TEXT,root_turn_count INTEGER NOT NULL CHECK(root_turn_count>=0),tool_call_count INTEGER NOT NULL CHECK(tool_call_count>=0),compaction_count INTEGER NOT NULL CHECK(compaction_count>=0),state TEXT NOT NULL CHECK(json_valid(state) AND json_type(state,'$.calls') IS NULL AND json_type(state,'$.open_turns') IS NULL AND json_type(state,'$.processes') IS NULL))",
    ),
    (
        "session_call_views",
        "CREATE TABLE session_call_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,call_id TEXT NOT NULL,value TEXT NOT NULL CHECK(json_valid(value)),PRIMARY KEY(session_id,call_id))",
    ),
    (
        "session_open_turn_views",
        "CREATE TABLE session_open_turn_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,turn_id TEXT NOT NULL,value TEXT NOT NULL CHECK(json_valid(value)),PRIMARY KEY(session_id,turn_id))",
    ),
    (
        "session_process_views",
        "CREATE TABLE session_process_views(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,process_id INTEGER NOT NULL CHECK(process_id>=0),value TEXT NOT NULL CHECK(json_valid(value)),PRIMARY KEY(session_id,process_id))",
    ),
    (
        "transcript_rows",
        "CREATE TABLE transcript_rows(session_id TEXT NOT NULL REFERENCES conversation_ids(id) ON DELETE CASCADE,anchor INTEGER NOT NULL CHECK(anchor>=0),lane INTEGER NOT NULL CHECK(lane=0),ordinal INTEGER NOT NULL CHECK(ordinal>=0),row TEXT NOT NULL CHECK(json_valid(row) AND json_type(row,'$.kind')='text'),call_id TEXT,PRIMARY KEY(session_id,anchor,lane,ordinal))",
    ),
    (
        "transcript_rows_call",
        "CREATE UNIQUE INDEX transcript_rows_call ON transcript_rows(session_id,call_id) WHERE call_id IS NOT NULL",
    ),
    (
        "agent_acknowledgements",
        "CREATE TABLE agent_acknowledgements(tree_id TEXT NOT NULL,agent_id TEXT NOT NULL,attempt_id TEXT NOT NULL,attention TEXT NOT NULL,ended_at INTEGER,acknowledged_at INTEGER NOT NULL CHECK(acknowledged_at>=0),CHECK(ended_at IS NULL OR ended_at>=0),PRIMARY KEY(tree_id,agent_id,attempt_id,attention,ended_at))",
    ),
    (
        "transcript_rows_preview",
        "CREATE INDEX transcript_rows_preview ON transcript_rows(session_id,json_extract(row,'$.kind'),anchor,ordinal) WHERE json_extract(row,'$.kind') IN ('assistant','user') AND json_extract(row,'$.text') <> ''",
    ),
    (
        "agent_trees",
        "CREATE TABLE agent_trees(tree_id TEXT PRIMARY KEY,root_agent_id TEXT NOT NULL,revision INTEGER NOT NULL CHECK(revision>0),host_generation INTEGER NOT NULL CHECK(host_generation>0),state TEXT NOT NULL CHECK(state IN('live','interrupted','restored_paused','tree_terminal','closed')),writer_mode TEXT NOT NULL CHECK(writer_mode IN('single_lease')),selected_tuple TEXT NOT NULL,launch_checkout TEXT NOT NULL,snapshot_json TEXT NOT NULL,current_epoch INTEGER NOT NULL CHECK(current_epoch>=0),forked_from TEXT CHECK(forked_from IS NULL OR json_valid(forked_from)))",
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
        "CREATE TABLE agent_attempts(tree_id TEXT NOT NULL,attempt_id TEXT NOT NULL,agent_id TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN('running','submitted','completed','completed_without_submission','failed','cancelled','recovery_required','closed','blocked','adopted')),turn_token INTEGER NOT NULL CHECK(turn_token>=1),turn_id TEXT,submit_harness_nudge INTEGER NOT NULL CHECK(submit_harness_nudge>=0 AND submit_harness_nudge<=2),candidate_id TEXT,retry_of TEXT,request_key TEXT,started_at INTEGER NOT NULL CHECK(started_at>=0),ended_at INTEGER CHECK(ended_at IS NULL OR ended_at>=0),blocked_kind TEXT,blocked_account TEXT,blocked_resets_at INTEGER,failure_kind TEXT,failure_message TEXT,elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0),turns INTEGER NOT NULL CHECK(turns>=0),tool_calls INTEGER NOT NULL CHECK(tool_calls>=0),input_tokens INTEGER NOT NULL CHECK(input_tokens>=0),output_tokens INTEGER NOT NULL CHECK(output_tokens>=0),spawn_identity TEXT CHECK((request_key IS NULL) = (spawn_identity IS NULL)),output_schema_json TEXT NOT NULL,schema_digest TEXT NOT NULL,applied_terminal_read_seqs TEXT NOT NULL CHECK(json_valid(applied_terminal_read_seqs) AND json_type(applied_terminal_read_seqs)='array'),PRIMARY KEY(tree_id,attempt_id),FOREIGN KEY(tree_id,agent_id) REFERENCES agent_nodes(tree_id,agent_id))",
    ),
    (
        "agent_attempts_request_key",
        "CREATE UNIQUE INDEX agent_attempts_request_key ON agent_attempts(tree_id,request_key) WHERE request_key IS NOT NULL",
    ),
    (
        "agent_candidates",
        "CREATE TABLE agent_candidates(tree_id TEXT NOT NULL,candidate_id TEXT NOT NULL,workspace_id TEXT NOT NULL,producing_agent_id TEXT NOT NULL,producing_attempt_id TEXT NOT NULL,base_commit TEXT NOT NULL,base_content TEXT NOT NULL,base_change_id TEXT,commit_id TEXT NOT NULL,content TEXT NOT NULL,change_id TEXT,sealed_at INTEGER NOT NULL CHECK(sealed_at>=0),adopted_by TEXT,adopted_evidence TEXT NOT NULL,merged_at TEXT,target_before TEXT,kind TEXT NOT NULL CHECK(kind IN('work','conflict')),source_candidate_id TEXT,conflict_target TEXT,conflict_paths TEXT NOT NULL,resolves TEXT,adopted_via TEXT,reverted_at TEXT,reverted_by TEXT,PRIMARY KEY(tree_id,candidate_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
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
        "agent_move_seeds",
        "CREATE TABLE agent_move_seeds(tree_id TEXT PRIMARY KEY REFERENCES agent_trees(tree_id) ON DELETE CASCADE,operation TEXT NOT NULL,capsule_digest TEXT NOT NULL CHECK(length(capsule_digest)=64),seed_digest TEXT NOT NULL CHECK(length(seed_digest)=64),seed TEXT NOT NULL CHECK(json_valid(seed)))",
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
        "product_conversations",
        "CREATE VIEW product_conversations AS SELECT s.id,s.node_tree_id AS tree_id,s.node_agent_id AS agent_id,'root' AS role,CASE WHEN v.session_id IS NULL THEN s.locator ELSE v.head_locator END AS locator,s.account,s.model,s.effort,s.composition,NULL AS template FROM sessions s LEFT JOIN session_views v ON v.session_id=s.id UNION ALL SELECT c.id,c.tree_id,c.agent_id,'child',COALESCE(v.head_locator,c.locator),n.account,n.tuple_id,n.effort,n.parent_composition,n.template FROM child_conversations c JOIN node_session_heads h ON h.child_id=c.id JOIN agent_nodes n ON n.tree_id=c.tree_id AND n.agent_id=c.agent_id LEFT JOIN session_views v ON v.session_id=c.id",
    ),
    (
        "root_conversation_identity_insert",
        "CREATE TRIGGER root_conversation_identity_insert AFTER INSERT ON sessions BEGIN INSERT INTO conversation_ids VALUES(NEW.id,'root'); END",
    ),
    (
        "root_conversation_identity_delete",
        "CREATE TRIGGER root_conversation_identity_delete AFTER DELETE ON sessions BEGIN DELETE FROM conversation_ids WHERE id=OLD.id; END",
    ),
    (
        "child_conversation_identity_insert",
        "CREATE TRIGGER child_conversation_identity_insert AFTER INSERT ON child_conversations BEGIN INSERT INTO conversation_ids VALUES(NEW.id,'child'); END",
    ),
    (
        "child_conversation_identity_delete",
        "CREATE TRIGGER child_conversation_identity_delete AFTER DELETE ON child_conversations BEGIN DELETE FROM conversation_ids WHERE id=OLD.id; END",
    ),
    (
        "agent_tree_epochs",
        "CREATE TABLE agent_tree_epochs(tree_id TEXT NOT NULL,epoch_no INTEGER NOT NULL CHECK(epoch_no>=1),snapshot_json TEXT NOT NULL,digest TEXT NOT NULL,PRIMARY KEY(tree_id,epoch_no),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_tree_runner_ancestors",
        "CREATE TABLE agent_tree_runner_ancestors(tree_id TEXT NOT NULL,runner_id TEXT NOT NULL CHECK(length(runner_id)>0),commits TEXT NOT NULL CHECK(json_valid(commits) AND json_type(commits)='array'),PRIMARY KEY(tree_id,runner_id),FOREIGN KEY(tree_id) REFERENCES agent_trees(tree_id))",
    ),
    (
        "agent_tree_custody",
        "CREATE TABLE agent_tree_custody(tree_id TEXT PRIMARY KEY,fence INTEGER NOT NULL CHECK(fence>=1),host_id TEXT NOT NULL CHECK(length(host_id)>0),host_instance TEXT NOT NULL CHECK(length(host_instance)>0),host_binary TEXT CHECK(host_binary IS NULL OR length(host_binary)>0),host_name TEXT NOT NULL CHECK(length(host_name)>0),claimed_at INTEGER NOT NULL CHECK(claimed_at>=0),renewed_at INTEGER NOT NULL CHECK(renewed_at>=0),released INTEGER NOT NULL CHECK(released IN(0,1)))",
    ),
    (
        "agent_retired_children",
        "CREATE TABLE agent_retired_children(tree_id TEXT NOT NULL REFERENCES agent_trees(tree_id) ON DELETE CASCADE,agent_id TEXT NOT NULL,summary TEXT NOT NULL CHECK(json_valid(summary) AND length(CAST(summary AS BLOB))<=2097152),PRIMARY KEY(tree_id,agent_id))",
    ),
    (
        "agent_child_archive_receipts",
        "CREATE TABLE agent_child_archive_receipts(tree_id TEXT NOT NULL REFERENCES agent_trees(tree_id) ON DELETE CASCADE,agent_id TEXT NOT NULL,attempt_id TEXT NOT NULL,head TEXT NOT NULL,runtime_revision INTEGER NOT NULL CHECK(runtime_revision>=0),receipt_id TEXT NOT NULL,sha256 TEXT NOT NULL,PRIMARY KEY(tree_id,agent_id,attempt_id,head,runtime_revision))",
    ),
];

/// Native product descriptor without test revisions.
#[cfg(not(target_arch = "wasm32"))]
pub const SCHEMA: Schema = Schema {
    noun: "product",
    stem: "product",
    archive: "product.sqlite3 and runtime.sqlite3 together",
    generation: GENERATION,
    objects: SCHEMA_OBJECTS,
    base_fingerprint: "32fba8b7a3167067c21b98499bb42a7debb63c28ab47fdb0d7b1c0512118b35f",
    revisions: &[],
};

/// Admission for either port of the product database.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn schema() -> Schema {
    super::test_support::schema(SCHEMA)
}
