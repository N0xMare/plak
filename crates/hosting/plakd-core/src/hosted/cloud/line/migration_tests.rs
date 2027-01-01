use std::path::PathBuf;

use plakd_wire_types::topology::Tier;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::*;
use crate::hosted::cloud::Stream;
use crate::hosted::cloud::call_detail::{CallDetailAnswer, CallTarget, CanonicalRead};
use crate::hosted::cloud::home::wire::LineDelta;
use crate::hosted::cloud::home::{
    DirectoryProjection, HistoryBatch, HistoryToolCall, IngressIdentity, McpListingReport,
    UsageEvent,
};
use crate::hosted::cloud::runner::directories::DirectoryQuery;
use crate::hosted::cloud::sql::{self, Bind::U64, Database as _, NativeDatabase, Sql};
use crate::hosted::cloud::tree::{
    CreateTree, CreatedLine, FactsGap, HeldInput, HistorySeed, HoldOutcome, LineControl,
    MovedSession, RootAccountRefused, TreeProfile,
};
use crate::hosted::product::{CommandEffect, RootCommandSubmission};
use crate::hosted::sessions::RunnerDisplay;
use crate::hosted::sessions::projector::SubmissionKind;
use crate::orchestration::protocol::NodeStatus;
use crate::orchestration::tree::{
    AgentCommand, AgentCommandKind, NodePlacement, NodeRecord, ProductAgentTree,
};

const TREE: &str = "tree:t-v10";
const OPERATION: &str = "tree:t-v10:root:create";

/// Exact frozen revision-10 Line catalog (the SQLite-only cut floor):
/// admission table, object protocol + timer tables, and all 20 line tables.
const LINE_V10_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS cloud_admission(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), app TEXT NOT NULL,
    schema_revision BLOB NOT NULL CHECK(typeof(schema_revision)='blob' AND length(schema_revision)=8),
    generation BLOB NOT NULL CHECK(typeof(generation)='blob' AND length(generation)=8))",
    // Object protocol kernel + timer tables.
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
    // Line revision-10 tables.
    "CREATE TABLE line_state(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), tree TEXT NOT NULL, line TEXT NOT NULL,
        operation TEXT NOT NULL, attempt TEXT, account TEXT NOT NULL, model TEXT NOT NULL,
        genesis TEXT NOT NULL, seed TEXT, request TEXT NOT NULL, created INTEGER NOT NULL,
        head TEXT NOT NULL,
        feed_seq INTEGER NOT NULL, phase TEXT NOT NULL)",
    "CREATE TABLE line_wait(
        call TEXT PRIMARY KEY, result TEXT NOT NULL) WITHOUT ROWID",
    "CREATE TABLE line_failure(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), count INTEGER NOT NULL)",
    "CREATE TABLE line_configure_retry(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), attempts INTEGER NOT NULL,
        not_before INTEGER NOT NULL)",
    "CREATE TABLE line_turn(
        command TEXT PRIMARY KEY, ord INTEGER NOT NULL UNIQUE, text TEXT NOT NULL,
        turn TEXT, interrupt INTEGER NOT NULL, fact TEXT, settled INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE line_command(
        command TEXT PRIMARY KEY, text_sha TEXT NOT NULL) WITHOUT ROWID",
    "CREATE TABLE line_topology(
        call TEXT PRIMARY KEY, reply TEXT, command TEXT) WITHOUT ROWID",
    "CREATE TABLE line_runner(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), runner TEXT NOT NULL,
        root TEXT NOT NULL, cwd TEXT NOT NULL)",
    "CREATE TABLE line_steer(
        command TEXT PRIMARY KEY, ord INTEGER NOT NULL UNIQUE, target_turn TEXT NOT NULL,
        text TEXT NOT NULL, applied INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE line_queue(
        command TEXT PRIMARY KEY, revision INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE line_compact(
        operation TEXT PRIMARY KEY, ord INTEGER NOT NULL UNIQUE, source TEXT,
        outcome TEXT) WITHOUT ROWID",
    "CREATE TABLE line_drain(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), admit TEXT)",
    "CREATE TABLE line_instruction(command TEXT PRIMARY KEY) WITHOUT ROWID",
    "CREATE TABLE line_runner_effect(
        call TEXT NOT NULL, attempt TEXT NOT NULL, verb TEXT NOT NULL, request TEXT NOT NULL,
        runner TEXT NOT NULL, claimed_at INTEGER NOT NULL, answer TEXT, acked INTEGER NOT NULL,
        consumed INTEGER NOT NULL, claim TEXT, PRIMARY KEY(call,attempt,verb)) WITHOUT ROWID",
    "CREATE TABLE line_runner_host(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), descriptor TEXT, sources TEXT,
        accepted TEXT, watched TEXT NOT NULL, woken TEXT NOT NULL, watch_ms INTEGER NOT NULL,
        watch_since INTEGER NOT NULL, watch_failures INTEGER NOT NULL)",
    "CREATE TABLE line_runner_part(
        call TEXT NOT NULL, attempt TEXT NOT NULL, verb TEXT NOT NULL, slot TEXT NOT NULL,
        part INTEGER NOT NULL, bytes BLOB NOT NULL,
        PRIMARY KEY(call,attempt,verb,slot,part)) WITHOUT ROWID",
    "CREATE TABLE line_composition(
        singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'),
        composition TEXT NOT NULL) STRICT",
    "CREATE TABLE line_mcp(
        singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'),
        listings TEXT NOT NULL) STRICT",
    "CREATE TABLE line_code_cells(
        call TEXT NOT NULL, part INTEGER NOT NULL, bytes BLOB NOT NULL,
        PRIMARY KEY(call, part)) STRICT",
    "CREATE TABLE line_delivery_retry(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), failures INTEGER NOT NULL) STRICT",
];

fn genesis_locator() -> SessionLocator {
    let operation = SessionOperationId::new(OPERATION).unwrap();
    AgentSessions::genesis_locator_for(&operation).unwrap()
}

fn fixture_line_id() -> NodeLineId {
    NodeLineId::parse(&genesis_locator().branch_id().to_string()).unwrap()
}

fn create_request() -> LineControl {
    let line = fixture_line_id();
    LineControl::Create {
        line: line.clone(),
        operation_id: OPERATION.to_owned(),
        node: Box::new(NodeRecord {
            agent_id: "root".to_owned(),
            parent_agent_id: None,
            depth: 0,
            description: "Root".to_owned(),
            prompt: String::new(),
            output_schema_json: String::new(),
            schema_digest: String::new(),
            template: None,
            tuple_id: "example-model".to_owned(),
            account: "openai-api".to_owned(),
            effort: None,
            status: NodeStatus::Running,
            workspace_id: "ws-launch".to_owned(),
            tier: Tier::Mutate,
            attempt_id: None,
            session_locator: None,
            path: PathBuf::from("/work/repo"),
            branch: None,
            active_turn: false,
            fold_order: None,
            line_id: Some(line),
            epoch_no: 0,
            placement: NodePlacement::default(),
            parent_composition: None,
            abandoned_turn: None,
        }),
        home_id: "00000000-0000-4000-8000-000000000060".to_owned(),
        settings_revision: 1,
        seed: None,
        composition: None,
        template: Some("coder".to_owned()),
        runner: Some("devbox".to_owned()),
        tools: Vec::new(),
        pinned_composition: None,
        pinned_mcp: None,
    }
}

fn build_line_v10_fixture(schema_revision: u64) -> NativeDatabase {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    for ddl in LINE_V10_DDL {
        connection.execute_batch(ddl).unwrap();
    }
    let db = NativeDatabase::hosted(connection);
    let genesis = genesis_locator().to_string();
    let line = fixture_line_id();
    let request = serde_json::to_string(&create_request()).unwrap();
    db.transaction::<_, sql::Error>(|tx| {
        tx.run(
            "INSERT INTO cloud_admission VALUES(1,?1,?2,?3)",
            &[Text(LINE_APP), U64(schema_revision), U64(1)],
        )?;
        tx.run(
            "INSERT INTO line_state VALUES(1,?1,?2,?3,NULL,?4,?5,?6,NULL,?7,1,?6,4,'open')",
            &[
                Text(TREE),
                Text(line.as_str()),
                Text(OPERATION),
                Text("openai-api"),
                Text("example-model"),
                Text(&genesis),
                Text(&request),
            ],
        )?;
        tx.run(
            "INSERT INTO line_turn VALUES('cmd-v10',1,'hello from v10',NULL,0,NULL,0)",
            &[],
        )?;
        tx.run("INSERT INTO line_command VALUES('cmd-v10','sha-v10')", &[])?;
        tx.run(
            "INSERT INTO line_runner VALUES(1,'devbox','/work','/work/repo')",
            &[],
        )?;
        tx.run(
            "INSERT INTO line_composition VALUES('line','\"direct\"')",
            &[],
        )?;
        tx.run("INSERT INTO line_delivery_retry VALUES(1,2)", &[])?;
        tx.run(
            "INSERT INTO line_runner_host VALUES(1,NULL,NULL,NULL,'[]','[]',0,0,0)",
            &[],
        )?;
        Ok(())
    })
    .unwrap();
    db
}

fn snapshot(db: &NativeDatabase) -> Vec<String> {
    db.transaction::<_, sql::Error>(|tx| {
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
            concat!(
                "SELECT tree, line, ",
                sql_i64!("feed_seq"),
                ", phase FROM line_state ORDER BY singleton"
            ),
            &[],
            |row| {
                out.push(format!(
                    "state|{}|{}|{}|{}",
                    row.text(0)?,
                    row.text(1)?,
                    row.i64(2)?,
                    row.text(3)?
                ));
                Ok(())
            },
        )?;
        tx.visit(
            "SELECT command, text FROM line_turn ORDER BY ord",
            &[],
            |row| {
                out.push(format!("turn|{}|{}", row.text(0)?, row.text(1)?));
                Ok(())
            },
        )?;
        Ok(out)
    })
    .unwrap()
}

fn has_table(db: &NativeDatabase, name: &str) -> bool {
    db.transaction::<_, sql::Error>(|tx| {
        Ok(tx
            .optional(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name=?1",
                &[Text(name)],
                |_| Ok(()),
            )?
            .is_some())
    })
    .unwrap()
}

#[test]
fn line_and_runtime_floor_constants_pin_sqlite_only_cut() {
    assert_eq!(OLDEST_LINE_STORE_REVISION, 10);
    assert_eq!(LINE_STORE_REVISION, 10);
    assert_eq!(READABLE_LINE_STORE_REVISION, 10);
    assert_eq!(plakous::sessions::OLDEST_RUNTIME_FORMAT_EPOCH, 43);
}

#[test]
fn line_rev10_golden_fixture_admits_cleanly_preserving_state() {
    let db = build_line_v10_fixture(10);
    let line = fixture_line_id();
    let object = db
        .transaction(|tx| admit(tx, line_object(&line), 1_000))
        .unwrap();
    assert_eq!(object.generation(), 2);

    db.transaction(|tx| {
        let rev = tx
            .optional(
                "SELECT schema_revision FROM cloud_admission WHERE singleton=1",
                &[],
                |row| row.u64(0),
            )?
            .unwrap();
        assert_eq!(rev, 10);

        let protocol = object.bind(tx)?;
        let current = state(&protocol)?.unwrap();
        assert_eq!(current.tree, TREE);
        assert_eq!(current.line, line);
        assert!(current.created);
        assert_eq!(current.feed_seq, 4);
        assert_eq!(current.phase, Phase::Open);
        assert_eq!(current.binding.account, "openai-api");
        assert_eq!(current.binding.model, "example-model");
        assert_eq!(current.binding.template.as_deref(), Some("coder"));
        assert_eq!(current.binding.runner.as_deref(), Some("devbox"));
        let active = current.turn.unwrap();
        assert_eq!(active.command, "cmd-v10");
        assert_eq!(active.text, "hello from v10");
        // Unsettled active turn arms the drive timer at admission.
        assert_eq!(protocol.next_alarm()?, Some(1_000));
        Ok::<_, Error>(())
    })
    .unwrap();

    // Re-admission advances generation cleanly while holding revision 10.
    let reopened = db
        .transaction(|tx| admit(tx, line_object(&line), 2_000))
        .unwrap();
    assert_eq!(reopened.generation(), 3);
}

#[test]
fn line_refuses_revisions_below_floor_and_above_readable_unchanged() {
    let line = fixture_line_id();
    for older in [9, 8, 1] {
        let db = build_line_v10_fixture(older);
        let before = snapshot(&db);
        let err = db
            .transaction(|tx| admit(tx, line_object(&line), 1_000))
            .unwrap_err();
        assert!(
            matches!(
                err,
                Error::Sql(sql::Error::OlderRevision {
                    stored,
                    supported: 10,
                }) if stored == older
            ),
            "revision {older}: unexpected {err:?}"
        );
        assert_eq!(
            refusal(&err).as_deref(),
            Some(
                format!(
                    "this line's storage is at revision {older}, older than revision 10, the \
                     oldest this build reads; the session must be deleted"
                )
                .as_str()
            )
        );
        assert_eq!(snapshot(&db), before, "revision {older} mutated database");
    }

    // Newer revision returns NewerRevision (retry_later) and refusal() is None.
    let newer_db = build_line_v10_fixture(11);
    let before = snapshot(&newer_db);
    let err = newer_db
        .transaction(|tx| admit(tx, line_object(&line), 1_000))
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Sql(sql::Error::NewerRevision {
                stored: 11,
                readable: 10,
            })
        ),
        "unexpected {err:?}"
    );
    assert_eq!(refusal(&err), None);
    assert_eq!(snapshot(&newer_db), before);

    // Co-located runtime session store below OLDEST_RUNTIME_FORMAT_EPOCH (43) refuses unchanged.
    let legacy_runtime_db = build_line_v10_fixture(10);
    legacy_runtime_db
        .transaction::<_, sql::Error>(|tx| {
            tx.run(
                "CREATE TABLE store_meta(singleton INTEGER PRIMARY KEY, format_epoch INTEGER NOT NULL)",
                &[],
            )?;
            tx.run("INSERT INTO store_meta VALUES(1, 42)", &[])?;
            Ok(())
        })
        .unwrap();
    let before = snapshot(&legacy_runtime_db);
    let err = legacy_runtime_db
        .transaction(|tx| admit(tx, line_object(&line), 1_000))
        .unwrap_err();
    assert_eq!(refusal(&err).as_deref(), Some(LEGACY_RUNTIME_REFUSAL));
    assert_eq!(snapshot(&legacy_runtime_db), before);
}

#[test]
fn line_chained_admit_in_migration_10_to_11_to_12_rolls_back_and_commits() {
    const V11_TABLE: (&str, &str) = (
        "line_v11_meta",
        "CREATE TABLE line_v11_meta(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), note TEXT NOT NULL) STRICT",
    );
    const V12_TABLE: (&str, &str) = (
        "line_v12_audit",
        "CREATE TABLE line_v12_audit(
        id TEXT PRIMARY KEY, revision INTEGER NOT NULL) STRICT",
    );

    let db = build_line_v10_fixture(10);
    let line = fixture_line_id();
    let before = snapshot(&db);

    let run_migration = |db: &NativeDatabase,
                         write_rev: u64,
                         readable_rev: u64,
                         fail_step: Option<u64>| {
        let mut steps = Vec::new();
        let result = db.transaction(|tx| {
            let admission = sql::admit_in(tx, LINE_APP, write_rev, readable_rev, |tx, step| {
                steps.push(step);
                sql::refuse_older(step, OLDEST_LINE_STORE_REVISION)?;
                Object::schema(tx, step)?;
                match step {
                    SchemaStep::Validate(10) => validate_schema(tx, 10),
                    SchemaStep::Validate(12) => {
                        validate_schema(tx, 10)?;
                        if !sql::has_schema(tx, &[V11_TABLE, V12_TABLE])? {
                            return Err(Error::Protocol("unexpected migrated line schema"));
                        }
                        Ok(())
                    }
                    SchemaStep::MigrateTo(11) => {
                        if fail_step == Some(11) {
                            return Err(Error::Sql(sql::Error::StorageFull));
                        }
                        tx.run(V11_TABLE.1, &[])?;
                        tx.run(
                            "INSERT INTO line_v11_meta SELECT 1, tree FROM line_state WHERE singleton=1",
                            &[],
                        )?;
                        Ok(())
                    }
                    SchemaStep::MigrateTo(12) => {
                        if fail_step == Some(12) {
                            return Err(Error::Sql(sql::Error::StorageFull));
                        }
                        tx.run(V12_TABLE.1, &[])?;
                        tx.run("INSERT INTO line_v12_audit VALUES('migrated', 12)", &[])?;
                        Ok(())
                    }
                    _ => Err(Error::Protocol("unsupported line store revision")),
                }
            })?;
            let object = Object::attach(tx, line_object(&line), admission.clone(), codec(), 1_000)?;
            Ok::<_, Error>((admission, object))
        });
        (steps, result)
    };

    // Mid-migration failure at rev 12 rolls back rev 11 DDL/DML and leaves rev 10 untouched.
    let (failed_steps, failed) = run_migration(&db, 12, 12, Some(12));
    assert_eq!(
        failed_steps,
        [
            SchemaStep::Validate(10),
            SchemaStep::MigrateTo(11),
            SchemaStep::MigrateTo(12),
        ]
    );
    assert!(matches!(failed, Err(Error::Sql(sql::Error::StorageFull))));
    assert!(!has_table(&db, V11_TABLE.0));
    assert!(!has_table(&db, V12_TABLE.0));
    assert_eq!(snapshot(&db), before);

    // Clean chained migration 10 -> 11 -> 12 commits atomically and preserves rev-10 state.
    let (steps, committed) = run_migration(&db, 12, 12, None);
    assert_eq!(
        steps,
        [
            SchemaStep::Validate(10),
            SchemaStep::MigrateTo(11),
            SchemaStep::MigrateTo(12),
            SchemaStep::Validate(12),
        ]
    );
    let (admission, object) = committed.unwrap();
    assert_eq!(admission.schema_revision(), 12);
    assert_eq!(admission.generation(), 2);
    assert!(has_table(&db, V11_TABLE.0));
    assert!(has_table(&db, V12_TABLE.0));

    db.transaction(|tx| {
        let protocol = object.bind(tx)?;
        let current = state(&protocol)?.unwrap();
        assert_eq!(current.tree, TREE);
        assert_eq!(current.feed_seq, 4);
        assert_eq!(current.turn.unwrap().command, "cmd-v10");

        let note = tx
            .optional(
                "SELECT note FROM line_v11_meta WHERE singleton=1",
                &[],
                |row| Ok(row.text(0)?.to_owned()),
            )?
            .unwrap();
        assert_eq!(note, TREE);

        let audit_rev = tx
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("revision"),
                    " FROM line_v12_audit WHERE id='migrated'"
                ),
                &[],
                |row| row.i64(0),
            )?
            .unwrap();
        assert_eq!(audit_rev, 12);
        Ok::<_, Error>(())
    })
    .unwrap();

    // Opening rev 12 with a lower write revision (10) and readable ceiling (12) never downgrades.
    let (keep_steps, kept) = run_migration(&db, 10, 12, None);
    assert_eq!(keep_steps, [SchemaStep::Validate(12)]);
    let (kept_admission, _) = kept.unwrap();
    assert_eq!(kept_admission.schema_revision(), 12);
    assert_eq!(kept_admission.generation(), 3);
}

#[test]
fn internal_actor_rpc_payloads_tolerate_additive_unknown_fields_without_weakening_external_dtos() {
    fn with_extra(mut value: Value) -> Value {
        value
            .as_object_mut()
            .unwrap()
            .insert("future_additive_field".to_owned(), json!("vNext"));
        value
    }

    // Internal actor-to-actor RPC types cleanly ignore additive unknown fields.
    let create = with_extra(serde_json::to_value(create_request()).unwrap());
    let mut create_with_node_extra = create.clone();
    create_with_node_extra["node"]["future_node_field"] = json!(true);
    create_with_node_extra["node"]["placement"]["future_placement_field"] = json!(true);
    create_with_node_extra["tools"] = json!([{
        "name": "list_agents",
        "description": "list",
        "schema": {},
        "future_tool_field": true
    }]);
    let parsed_create: LineControl = serde_json::from_value(create_with_node_extra).unwrap();
    assert!(matches!(parsed_create, LineControl::Create { tools, .. } if tools.len() == 1));

    // Digest-committed DTOs remain strictly deny_unknown_fields so distinct payloads
    // can never collapse to the same committed genesis or effect-receipt digest.
    let effect = CommandEffect {
        line_id: fixture_line_id(),
        expected_locator: None,
        expected_attempt: None,
        command: AgentCommand::intent(
            "cmd-strict",
            "root",
            None,
            AgentCommandKind::RootBatch,
            "hi",
            vec![],
        ),
        root: Some(RootCommandSubmission {
            session_id: "sess".to_owned(),
            kind: SubmissionKind::RootStart,
            target_turn_id: None,
            queue: None,
        }),
    };
    let effect_base = serde_json::to_value(&effect).unwrap();
    assert!(serde_json::from_value::<CommandEffect>(with_extra(effect_base.clone())).is_err());
    let mut bad_cmd = effect_base.clone();
    bad_cmd["command"]["future_cmd_field"] = json!(1);
    assert!(serde_json::from_value::<CommandEffect>(bad_cmd).is_err());
    let mut bad_root = effect_base;
    bad_root["root"]["future_root_field"] = json!(2);
    assert!(serde_json::from_value::<CommandEffect>(bad_root).is_err());

    let seed = HistorySeed {
        source_line: fixture_line_id(),
        source_head: genesis_locator().to_string(),
        history_digest: "a".repeat(64),
        moved: Some(MovedSession {
            feed_base: 5,
            notice: "moved".to_owned(),
        }),
    };
    let seed_base = serde_json::to_value(&seed).unwrap();
    assert!(serde_json::from_value::<HistorySeed>(with_extra(seed_base.clone())).is_err());
    let mut bad_moved = seed_base;
    bad_moved["moved"]["future_moved"] = json!(true);
    assert!(serde_json::from_value::<HistorySeed>(bad_moved).is_err());

    let boot = ProductAgentTree::bootstrap_root_at(
        "00000000-0000-4000-8000-000000000070".to_owned(),
        "00000000-0000-4000-8000-000000000070".to_owned(),
        "openai:gpt-5".to_owned(),
        PathBuf::from("/work/repo"),
        "initial".to_owned(),
        NodePlacement::default(),
    )
    .unwrap();
    let create_tree = CreateTree {
        home_id: "00000000-0000-4000-8000-000000000060".to_owned(),
        tree_id: "00000000-0000-4000-8000-000000000070".to_owned(),
        session_id: "00000000-0000-4000-8000-000000000070".to_owned(),
        settings_revision: 1,
        profile: TreeProfile {
            name: None,
            epoch: boot.header_snapshot().clone(),
            composition: plakd_wire_types::CompositionSelection::default(),
        },
        runner: RunnerDisplay {
            name: "devbox".to_owned(),
            runner_id: "machine".to_owned(),
            workspace_root: PathBuf::from("/work"),
            workspace_cwd: PathBuf::from("/work/repo"),
        },
        seed: None,
        imported_rows: Vec::new(),
        clone: None,
    };
    assert!(
        serde_json::from_value::<CreateTree>(with_extra(
            serde_json::to_value(&create_tree).unwrap()
        ))
        .is_err()
    );

    // Non-digest-committed CreatedLine wrapper still tolerates its own additive fields.
    let created_line = CreatedLine {
        line: fixture_line_id(),
        head: genesis_locator().to_string(),
        seed: Some(seed),
    };
    let created_json = with_extra(serde_json::to_value(&created_line).unwrap());
    assert_eq!(
        serde_json::from_value::<CreatedLine>(created_json).unwrap(),
        created_line
    );

    assert_eq!(
        serde_json::from_value::<FactsGap>(with_extra(json!({"resend_after": 7}))).unwrap(),
        FactsGap { resend_after: 7 }
    );
    assert!(
        serde_json::from_value::<HeldInput>(with_extra(json!({
            "kind": "steer", "command": "c1", "text": "hello"
        })))
        .is_ok()
    );
    // Legacy `HeldInput::Turn`, `HoldOutcome::Refused`, `LineControl::Hold`,
    // and `TreeRequest::LineRefused` JSON without additive upgrade-continuity
    // fields decode cleanly with backward-compatible defaults.
    let legacy_turn: HeldInput = serde_json::from_value(json!({
        "kind": "turn", "command": "c1", "revision": 1, "text": "hi", "instruction": false
    }))
    .unwrap();
    assert!(matches!(legacy_turn, HeldInput::Turn { held: true, .. }));
    assert!(
        serde_json::to_value(&legacy_turn)
            .unwrap()
            .get("held")
            .is_none(),
        "default held=true is omitted for wire compatibility"
    );
    let legacy_hold: LineControl =
        serde_json::from_value(json!({"op": "hold", "move_no": 3})).unwrap();
    assert!(matches!(
        legacy_hold,
        LineControl::Hold {
            move_no: 3,
            allow_refused: false,
            discard_unstarted: false
        }
    ));
    let legacy_refused: TreeRequest = serde_json::from_value(json!({
        "kind": "line_refused",
        "line": fixture_line_id(),
        "reason": "boom"
    }))
    .unwrap();
    assert!(matches!(
        legacy_refused,
        TreeRequest::LineRefused {
            reseed: false,
            unrecoverable: false,
            ..
        }
    ));
    assert!(
        serde_json::from_value::<HoldOutcome>(with_extra(json!({
            "kind": "refused", "reason": "busy"
        })))
        .is_ok()
    );
    let legacy_outcome: HoldOutcome = serde_json::from_value(json!({
        "kind": "held", "head": "h1", "history_digest": "d1"
    }))
    .unwrap();
    assert!(matches!(
        legacy_outcome,
        HoldOutcome::Held {
            pinned_composition: None,
            pinned_mcp: None,
            ..
        }
    ));
    let held_json = serde_json::to_value(&legacy_outcome).unwrap();
    assert!(held_json.get("pinned_composition").is_none());
    assert!(held_json.get("pinned_mcp").is_none());

    let legacy_release: LineControl =
        serde_json::from_value(json!({"op": "release", "move_no": 4})).unwrap();
    assert_eq!(
        legacy_release,
        LineControl::Release {
            move_no: 4,
            resume_adopted: false,
            admit: None,
        }
    );
    let release_json = serde_json::to_value(&legacy_release).unwrap();
    assert!(release_json.get("resume_adopted").is_none());
    assert!(release_json.get("admit").is_none());

    let resume_all: LineControl = serde_json::from_value(with_extra(json!({
        "op": "release", "move_no": 4, "resume_adopted": true
    })))
    .unwrap();
    assert_eq!(
        resume_all,
        LineControl::Release {
            move_no: 4,
            resume_adopted: true,
            admit: None,
        }
    );
    let resume_one: LineControl = serde_json::from_value(with_extra(json!({
        "op": "release", "move_no": 4, "resume_adopted": true, "admit": "cmd-1"
    })))
    .unwrap();
    assert_eq!(
        resume_one,
        LineControl::Release {
            move_no: 4,
            resume_adopted: true,
            admit: Some("cmd-1".to_owned()),
        }
    );
    let held_with_pins: HoldOutcome = serde_json::from_value(with_extra(json!({
        "kind": "held",
        "head": "h1",
        "history_digest": "d1",
        "pinned_composition": plakd_wire_types::CompositionSelection::CodeModeJs.as_str(),
        "pinned_mcp": { "lebop": [] }
    })))
    .unwrap();
    assert!(matches!(
        held_with_pins,
        HoldOutcome::Held {
            pinned_composition: Some(plakd_wire_types::CompositionSelection::CodeModeJs),
            pinned_mcp: Some(_),
            ..
        }
    ));
    let account_refused = RootAccountRefused {
        account_refused: plakd_wire_types::AccountChoiceRefusal::RootBusy,
    };
    assert_eq!(
        serde_json::from_value::<RootAccountRefused>(with_extra(
            serde_json::to_value(&account_refused).unwrap()
        ))
        .unwrap(),
        account_refused
    );
    assert!(
        serde_json::from_value::<LineDelta>(with_extra(json!({
            "kind": "text", "turn": "t1", "text": "hello"
        })))
        .is_ok()
    );
    assert!(
        serde_json::from_value::<DirectoryProjection>(with_extra(json!({
            "proto": 1, "stream": {"src": "tree:t", "dst": "home"}, "revision": 1, "body": null
        })))
        .is_ok()
    );
    assert!(serde_json::from_value::<QueueEdit>(with_extra(json!({"op": "resume"}))).is_ok());
    assert!(
        serde_json::from_value::<UsageEvent>(with_extra(json!({
            "id": "l:t", "account": "openai", "recorded_at": 1,
            "input_tokens": 1, "output_tokens": 1, "reasoning_tokens": 0,
            "cached_input_tokens": 0, "cache_write_tokens": 0, "model_calls": 1
        })))
        .is_ok()
    );
    assert!(serde_json::from_value::<HistoryBatch>(with_extra(json!({
        "tree": "tree:t",
        "entries": [{"turn_id": "t1", "ord": 0, "role": "user", "text": "hi", "created_at": 1, "future": 1}]
    })))
    .is_ok());
    assert!(
        serde_json::from_value::<HistoryToolCall>(with_extra(json!({
            "tool": "sessions_list", "arguments": {}
        })))
        .is_ok()
    );
    assert!(
        serde_json::from_value::<McpListingReport>(with_extra(json!({
            "kind": "failed", "failure": "offline"
        })))
        .is_ok()
    );
    assert!(serde_json::from_value::<CanonicalRead>(with_extra(json!({"kind": "absent"}))).is_ok());
    assert!(
        serde_json::from_value::<CallTarget>(with_extra(json!({
            "kind": "unavailable", "reason": "gone"
        })))
        .is_ok()
    );
    assert!(
        serde_json::from_value::<CallDetailAnswer>(with_extra(json!({
            "session_id": "s", "call_id": "c", "agent_id": null, "target": null, "canonical": null
        })))
        .is_ok()
    );

    // External auth / HTTP DTOs remain strictly deny_unknown_fields.
    assert!(
        serde_json::from_value::<IngressIdentity>(with_extra(json!({
            "principal": "owner", "exp": 999
        })))
        .is_err()
    );
    assert!(DirectoryQuery::parse(r#"{"query":"abc","future_additive_field":true}"#).is_none());
}

#[test]
fn hybrid_control_command_payload_is_rejected_without_closing_open_line() {
    let db = build_line_v10_fixture(10);
    let line = fixture_line_id();
    let object = db
        .transaction(|tx| admit(tx, line_object(&line), 1_000))
        .unwrap();

    let send = |seq: i64, msg_id: &str, body: Value| -> Settlement {
        let envelope = Envelope {
            proto: LINE_REVISION,
            stream: Stream {
                src: TREE.to_owned(),
                dst: line_object(&line),
            },
            seq,
            msg_id: msg_id.to_owned(),
            expect: Expectations::default(),
            body,
        };
        let delivery = db
            .transaction(|tx| receive(&object.bind(tx)?, &envelope, 0, 1_010))
            .unwrap();
        match delivery {
            Delivery::Receipt(receipt) => receipt.settlement,
            other => panic!("expected receipt, got {other:?}"),
        }
    };

    // Hybrid `op: "close"` carrying `command_id` must be rejected without closing the line.
    assert_eq!(
        send(
            1,
            "hybrid-1",
            json!({"op": "close", "command_id": "cmd-bad"})
        ),
        Settlement::Applied(json!("rejected"))
    );

    // Hybrid `op: "close"` carrying full CommandEffect fields must also be rejected.
    let mut mixed = serde_json::to_value(CommandEffect {
        line_id: line.clone(),
        expected_locator: None,
        expected_attempt: None,
        command: AgentCommand::intent(
            "cmd-hybrid",
            "root",
            None,
            AgentCommandKind::RootBatch,
            "hi",
            vec![],
        ),
        root: None,
    })
    .unwrap();
    mixed["op"] = json!("close");
    assert_eq!(
        send(2, "hybrid-2", mixed),
        Settlement::Applied(json!("rejected"))
    );

    // Open line and its active turn remain completely untouched.
    db.transaction(|tx| {
        let current = state(&object.bind(tx)?)?.unwrap();
        assert_eq!(current.phase, Phase::Open);
        assert_eq!(current.turn.unwrap().command, "cmd-v10");
        Ok::<_, Error>(())
    })
    .unwrap();
}
