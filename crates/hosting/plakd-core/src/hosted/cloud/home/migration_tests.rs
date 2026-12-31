use std::sync::Arc;

use rusqlite::Connection;
use serde_json::json;

use super::super::sql::{self, Bind, Database, NativeDatabase, QueryOutcome, Row, Sql};
use super::*;

const HOME_ID: &str = "00000000-0000-4000-8000-000000000060";
const TREE_ID: &str = "00000000-0000-4000-8000-000000000061";

/// Exact frozen revision-6 Home catalog (the SQLite-only cut floor):
/// admission table, object protocol + timer tables, Home v1..v6 tables,
/// v2..v6 indexes, and v3 views, WITHOUT the revision-7 project tables.
const HOME_V6_DDL: &[&str] = &[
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
    // Home v1 core tables.
    "CREATE TABLE home_identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1), id TEXT NOT NULL)",
    "CREATE TABLE home_settings(revision BLOB PRIMARY KEY, document TEXT NOT NULL) WITHOUT ROWID",
    "CREATE TABLE home_runner_pin(name TEXT PRIMARY KEY, machine TEXT NOT NULL UNIQUE, pin TEXT NOT NULL) WITHOUT ROWID",
    "CREATE TABLE home_directory(tree TEXT PRIMARY KEY, revision BLOB NOT NULL, row TEXT) WITHOUT ROWID",
    "CREATE TABLE home_new_session(request_id TEXT PRIMARY KEY, request TEXT NOT NULL,
         tree_id TEXT NOT NULL UNIQUE, settings_revision BLOB NOT NULL, result TEXT) WITHOUT ROWID",
    "CREATE TABLE home_stop_session(request_id TEXT PRIMARY KEY, request TEXT NOT NULL,
         result TEXT, settled_at INTEGER) WITHOUT ROWID",
    // Home v2 lifecycle tables + index.
    "CREATE TABLE home_session_override(tree TEXT PRIMARY KEY, title TEXT,
         title_set INTEGER NOT NULL, archived INTEGER NOT NULL, deleted INTEGER NOT NULL,
         updated_at INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE home_usage_event(id TEXT PRIMARY KEY, account TEXT NOT NULL,
         recorded_at INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
         output_tokens INTEGER NOT NULL, reasoning_tokens INTEGER NOT NULL,
         cached_input_tokens INTEGER NOT NULL, cache_write_tokens INTEGER NOT NULL,
         model_calls INTEGER NOT NULL, cost_micros INTEGER) WITHOUT ROWID",
    "CREATE TABLE home_blob(command_id TEXT NOT NULL, ord INTEGER NOT NULL,
         name TEXT NOT NULL, media_type TEXT NOT NULL, chunk_idx INTEGER NOT NULL,
         created_at INTEGER NOT NULL, data BLOB NOT NULL,
         PRIMARY KEY(command_id,ord,chunk_idx)) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS home_usage_event_recorded_at ON home_usage_event(recorded_at)",
    // Home v3 history tables + index + read-only views.
    "CREATE TABLE home_history_turn(id INTEGER PRIMARY KEY AUTOINCREMENT, tree TEXT NOT NULL,
         turn_id TEXT NOT NULL, ord INTEGER NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
         created_at INTEGER NOT NULL, UNIQUE(tree,turn_id,ord))",
    "CREATE VIRTUAL TABLE home_history_fts USING fts5(tree UNINDEXED, turn_id UNINDEXED,
         role UNINDEXED, text, tokenize='unicode61')",
    "CREATE INDEX IF NOT EXISTS home_history_turn_recent ON home_history_turn(tree,created_at,id)",
    "CREATE VIEW sessions_v AS SELECT json_extract(d.row,'$.session') AS session_id,
         d.tree AS tree,
         CASE WHEN o.title_set=1 THEN o.title ELSE json_extract(d.row,'$.title') END AS title,
         json_extract(d.row,'$.workspace') AS workspace,
         json_extract(d.row,'$.runner.name') AS runner,
         json_extract(d.row,'$.status') AS status,
         json_extract(d.row,'$.created_at') AS created_at,
         json_extract(d.row,'$.updated_at') AS updated_at,
         (coalesce(o.archived,0)=1 OR coalesce(json_extract(d.row,'$.archived'),0)=1) AS archived
         FROM home_directory d LEFT JOIN home_session_override o ON o.tree=d.tree
         WHERE d.row IS NOT NULL AND coalesce(o.deleted,0)=0
         AND json_extract(d.row,'$.session') IS NOT NULL",
    "CREATE VIEW history_turns_v AS SELECT id, tree, turn_id, ord, role, text, created_at
         FROM home_history_turn",
    "CREATE VIEW usage_events_v AS SELECT id, account, 1 AS turns, model_calls, input_tokens,
         output_tokens, reasoning_tokens, cached_input_tokens, cache_write_tokens, cost_micros,
         recorded_at FROM home_usage_event",
    // Home v4 wire tables + index.
    "CREATE TABLE home_wire_ticket(ticket TEXT PRIMARY KEY, verified TEXT NOT NULL,
         until INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE home_wire_upload(conn TEXT NOT NULL, blob TEXT NOT NULL,
         start INTEGER NOT NULL, complete INTEGER NOT NULL, at INTEGER NOT NULL,
         bytes BLOB NOT NULL, PRIMARY KEY(conn,blob,start)) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS home_stop_session_settled ON home_stop_session(settled_at)
     WHERE settled_at IS NOT NULL",
    // Home v5 MCP listing table.
    "CREATE TABLE home_mcp_listing(key TEXT PRIMARY KEY, listing TEXT, fetched_at INTEGER,
     failure TEXT, failed_at INTEGER, touched_at INTEGER NOT NULL) WITHOUT ROWID",
    // Home v6 runner roots, staged imports, and redelivery failure counters.
    "CREATE TABLE home_runner_roots(name TEXT PRIMARY KEY, machine TEXT NOT NULL, roots TEXT NOT NULL) WITHOUT ROWID",
    "CREATE TABLE home_import_stage(stage_key TEXT PRIMARY KEY, chunks INTEGER NOT NULL,
         size INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE home_import_chunk(stage_key TEXT NOT NULL, chunk_idx INTEGER NOT NULL,
         data BLOB NOT NULL, PRIMARY KEY(stage_key,chunk_idx)) WITHOUT ROWID",
    "CREATE TABLE home_import_hold(tree_id TEXT PRIMARY KEY, stage_key TEXT NOT NULL) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS home_import_hold_stage ON home_import_hold(stage_key)",
    "CREATE TABLE home_redelivery_failures(dst TEXT PRIMARY KEY, failures INTEGER NOT NULL) WITHOUT ROWID",
];

fn settings_json() -> String {
    serde_json::to_string(&tests::settings(&["owner"])).unwrap()
}

fn build_home_v6_fixture(schema_revision: u64) -> NativeDatabase {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    for ddl in HOME_V6_DDL {
        connection.execute_batch(ddl).unwrap();
    }
    let db = NativeDatabase::hosted(connection);
    let tree_key = format!("tree:{TREE_ID}");
    let settings = settings_json();
    let pin_json = serde_json::to_string(&tests::pin()).unwrap();
    let directory_row = json!({
        "session": "sess-v6",
        "title": "auto v6 title",
        "workspace": "/work/repo",
        "runner": { "name": "devbox", "runner_id": "machine" },
        "status": "idle",
        "created_at": 100,
        "updated_at": 200,
        "archived": false
    })
    .to_string();
    db.transaction::<_, sql::Error>(|tx| {
        tx.run(
            "INSERT INTO cloud_admission VALUES(1,?1,?2,?3)",
            &[Text(KEY), U64(schema_revision), U64(1)],
        )?;
        tx.run("INSERT INTO home_identity VALUES(1,?1)", &[Text(HOME_ID)])?;
        tx.run(
            "INSERT INTO home_settings VALUES(?1,?2)",
            &[U64(1), Text(&settings)],
        )?;
        tx.run(
            "INSERT INTO home_runner_pin VALUES(?1,?2,?3)",
            &[Text("devbox"), Text("machine"), Text(&pin_json)],
        )?;
        tx.run(
            "INSERT INTO home_runner_roots VALUES(?1,?2,?3)",
            &[Text("devbox"), Text("machine"), Text(r#"["/work"]"#)],
        )?;
        tx.run(
            "INSERT INTO home_directory VALUES(?1,?2,?3)",
            &[Text(&tree_key), U64(4), Text(&directory_row)],
        )?;
        tx.run(
            "INSERT INTO home_session_override VALUES(?1,?2,?3,?4,?5,?6)",
            &[
                Text(&tree_key),
                Text("Pinned v6 title"),
                Bind::I64(1),
                Bind::I64(0),
                Bind::I64(0),
                Bind::I64(500),
            ],
        )?;
        tx.run(
            "INSERT INTO home_usage_event VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            &[
                Text("line-v6:turn-1"),
                Text("openai"),
                Bind::I64(900),
                Bind::I64(120),
                Bind::I64(45),
                Bind::I64(10),
                Bind::I64(20),
                Bind::I64(5),
                Bind::I64(2),
                Bind::I64(300),
            ],
        )?;
        tx.run(
            "INSERT INTO home_history_turn(id,tree,turn_id,ord,role,text,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            &[
                Bind::I64(1),
                Text(&tree_key),
                Text("turn-1"),
                Bind::I64(0),
                Text("user"),
                Text("golden rev6 history prose"),
                Bind::I64(850),
            ],
        )?;
        tx.run(
            "INSERT INTO home_history_fts(rowid,tree,turn_id,role,text)
             VALUES(?1,?2,?3,?4,?5)",
            &[
                Bind::I64(1),
                Text(&tree_key),
                Text("turn-1"),
                Text("user"),
                Text("golden rev6 history prose"),
            ],
        )?;
        tx.run(
            "INSERT INTO home_redelivery_failures VALUES(?1,?2)",
            &[Text(&tree_key), Bind::I64(3)],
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
        for query in [
            "SELECT id FROM home_identity ORDER BY singleton",
            "SELECT hex(revision), document FROM home_settings ORDER BY revision",
            "SELECT tree, hex(revision), coalesce(row,'') FROM home_directory ORDER BY tree",
            "SELECT tree, coalesce(title,''), CAST(title_set AS TEXT), CAST(archived AS TEXT),
             CAST(deleted AS TEXT) FROM home_session_override ORDER BY tree",
            "SELECT id, account, CAST(input_tokens AS TEXT), CAST(output_tokens AS TEXT)
             FROM home_usage_event ORDER BY id",
            "SELECT tree, turn_id, text FROM home_history_turn ORDER BY id",
            "SELECT dst, CAST(failures AS TEXT) FROM home_redelivery_failures ORDER BY dst",
        ] {
            tx.visit(query, &[], |row| {
                let mut cols = Vec::new();
                let mut i = 0;
                while let Ok(text) = row.text(i) {
                    cols.push(text.to_owned());
                    i += 1;
                }
                out.push(format!("row|{query}|{}", cols.join("|")));
                Ok(())
            })?;
        }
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

struct FailOnSqlDb {
    inner: Arc<NativeDatabase>,
    fail_on: &'static str,
}

struct FailOnSqlTx<'a, S: Sql> {
    inner: &'a S,
    fail_on: &'static str,
}

impl<S: Sql> Sql for FailOnSqlTx<'_, S> {
    fn run(&self, statement: &str, binds: &[Bind<'_>]) -> std::result::Result<usize, sql::Error> {
        if statement.contains(self.fail_on) {
            return Err(sql::Error::StorageFull);
        }
        self.inner.run(statement, binds)
    }

    fn query(
        &self,
        statement: &str,
        max_rows: usize,
    ) -> std::result::Result<QueryOutcome, sql::Error> {
        self.inner.query(statement, max_rows)
    }

    fn visit(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        visit: impl FnMut(&Row) -> std::result::Result<(), sql::Error>,
    ) -> std::result::Result<(), sql::Error> {
        self.inner.visit(statement, binds, visit)
    }
}

impl Database for FailOnSqlDb {
    type Tx<'a>
        = FailOnSqlTx<'a, sql::NativeTransaction<'a>>
    where
        Self: 'a;

    fn transaction<T, E: From<sql::Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.inner.transaction(|tx| {
            let wrapped = FailOnSqlTx {
                inner: tx,
                fail_on: self.fail_on,
            };
            operation(&wrapped)
        })
    }
}

fn legacy_settings_with_removed_amp_fields(principals: &[&str]) -> String {
    let mut base = tests::settings(principals);
    let helper = base.templates["coder"].clone();
    base.templates.insert("helper".to_owned(), helper);
    let mut value = serde_json::to_value(base).unwrap();
    value["line_tools"] = json!({
        "root_external_agents": true,
        "external_agent_default_mode": "smart",
        "templates": {
            "coder": {
                "external_agents": true,
                "mcp": ["amp"],
                "exposure": {
                    "amp": "eager",
                    "mcp:amp": "eager",
                    "web": "deferred"
                }
            },
            "helper": {
                "external_agents": false,
                "exposure": {
                    "amp": "eager"
                }
            }
        },
        "mcp": {
            "amp": {
                "url": "https://amp-mcp.example/mcp",
                "gateway": true,
                "headers": {
                    "X-Workspace": "ws-1"
                }
            }
        }
    });
    value.to_string()
}

#[test]
fn home_floor_constants_pin_sqlite_only_cut() {
    assert_eq!(OLDEST_REVISION, 6);
    assert_eq!(WRITE_REVISION, 8);
    assert_eq!(READABLE_REVISION, 8);
}

#[test]
fn home_rev6_golden_fixture_migrates_atomically_to_rev8_preserving_state() {
    let db = build_home_v6_fixture(6);
    assert!(!has_table(&db, "home_project"));
    assert!(!has_table(&db, "home_session_folder"));

    let home = Home::open(&db, "ignored-candidate-id", 1_000).unwrap();
    assert_eq!(home.id(), HOME_ID);
    assert_eq!(home.schema_revision(), 8);
    assert_eq!(home.generation(), 2);
    assert!(has_table(&db, "home_project"));
    assert!(has_table(&db, "home_session_folder"));

    db.transaction(|tx| {
        let tx = home.bind(tx)?;
        let current_settings = tx.settings()?;
        assert_eq!(current_settings.revision, 1);
        assert_eq!(
            current_settings.document.as_ref().unwrap().principals,
            ["owner"]
        );

        let rows = tx.directory()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stream.src, format!("tree:{TREE_ID}"));
        let body = rows[0].body.as_ref().unwrap();
        assert_eq!(body["session"], "sess-v6");
        assert_eq!(body["title"], "Pinned v6 title");

        let usage = tx.usage_rollups(2_000)?;
        let openai = &usage.h24["openai"];
        assert_eq!(openai.turns, 1);
        assert_eq!(openai.input_tokens, 120);
        assert_eq!(openai.output_tokens, 45);
        assert_eq!(openai.cost_micros, Some(300));

        assert_eq!(tx.runner_pin("devbox")?, Some(tests::pin()));
        let roots = tx.runner_roots()?;
        let devbox_roots = roots.get("devbox").unwrap();
        assert_eq!(devbox_roots.machine, "machine");
        assert_eq!(devbox_roots.roots, ["/work"]);

        let failures = tx.redelivery_failure_counts()?;
        assert_eq!(failures.get(&format!("tree:{TREE_ID}")), Some(&3));

        assert_eq!(tx.projects()?.projects, []);

        let history_text = tx.protocol().sql().optional(
            "SELECT text FROM history_turns_v WHERE turn_id='turn-1'",
            &[],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        assert_eq!(history_text.as_deref(), Some("golden rev6 history prose"));
        Ok::<_, Error>(())
    })
    .unwrap();

    // A subsequent open stays at revision 8 and advances generation idempotently.
    let reopened = Home::open(&db, "ignored-candidate-2", 2_000).unwrap();
    assert_eq!(reopened.id(), HOME_ID);
    assert_eq!(reopened.schema_revision(), 8);
    assert_eq!(reopened.generation(), 3);
}

#[test]
fn home_rev6_and_rev7_with_legacy_external_agent_settings_migrate_cleanly_to_rev8() {
    use plakd_wire_types::HostedSettings;
    use plakd_wire_types::hosted_settings::HostedToolExposure;

    let legacy_rev1 = legacy_settings_with_removed_amp_fields(&["owner"]);
    let legacy_rev2 = legacy_settings_with_removed_amp_fields(&["owner", "member"]);

    // Strict decoding (used by PUT /api/settings and PUT /admin/settings) must
    // still refuse the legacy payload.
    assert!(serde_json::from_str::<HostedSettings>(&legacy_rev2).is_err());

    for start_revision in [6_u64, 7_u64] {
        let db = build_home_v6_fixture(start_revision);
        db.transaction::<_, sql::Error>(|tx| {
            if start_revision >= 7 {
                for (_, ddl) in projects::V7_SCHEMA {
                    tx.run(ddl, &[])?;
                }
            }
            tx.run(
                "UPDATE home_settings SET document=?1 WHERE revision=?2",
                &[Text(&legacy_rev1), U64(1)],
            )?;
            tx.run(
                "INSERT INTO home_settings VALUES(?1,?2)",
                &[U64(2), Text(&legacy_rev2)],
            )?;
            Ok(())
        })
        .unwrap();

        let home = Home::open(&db, "ignored-candidate-id", 1_000).unwrap();
        assert_eq!(home.id(), HOME_ID);
        assert_eq!(home.schema_revision(), 8);
        assert!(has_table(&db, "home_project"));
        assert!(has_table(&db, "home_session_folder"));

        db.transaction(|tx| {
            let tx = home.bind(tx)?;
            let current = tx.settings()?;
            assert_eq!(current.revision, 2);
            let doc = current.document.as_ref().unwrap();
            assert_eq!(doc.principals, ["owner", "member"]);
            let line_tools = doc.line_tools.as_ref().unwrap();
            assert_eq!(line_tools.templates["coder"].mcp, ["amp"]);
            assert_eq!(
                line_tools.templates["coder"].exposure,
                [
                    ("mcp:amp".to_owned(), HostedToolExposure::Eager),
                    ("web".to_owned(), HostedToolExposure::Deferred),
                ]
                .into()
            );
            assert_eq!(line_tools.templates["helper"].mcp, Vec::<String>::new());
            assert_eq!(line_tools.templates["helper"].exposure, BTreeMap::new());
            assert!(line_tools.mcp["amp"].gateway);
            assert_eq!(
                line_tools.mcp["amp"]
                    .headers
                    .get("X-Workspace")
                    .map(String::as_str),
                Some("ws-1")
            );

            // Older historical settings revisions are scrubbed too so
            // settings_at(1) decodes cleanly.
            let historic = tx.settings_at(1)?.unwrap();
            assert_eq!(historic.principals, ["owner"]);
            assert!(
                !historic.line_tools.as_ref().unwrap().templates["coder"]
                    .exposure
                    .contains_key("amp")
            );

            // The migrated document itself admits cleanly via PUT.
            assert!(matches!(
                tx.put_settings(2, doc)?,
                SettingsUpdate::Updated { revision: 3, .. }
            ));

            // PUT still strictly refuses legacy `exposure.amp` with the exact
            // exposure refusal message.
            let mut rejected = doc.clone();
            rejected
                .line_tools
                .as_mut()
                .unwrap()
                .templates
                .get_mut("coder")
                .unwrap()
                .exposure
                .insert("amp".to_owned(), HostedToolExposure::Eager);
            let Err(Error::Operation(error)) = tx.put_settings(3, &rejected) else {
                panic!("expected exposure.amp refusal on put_settings");
            };
            assert!(
                error.to_string().contains("exposure names `amp`"),
                "unexpected refusal: {error}"
            );
            Ok::<_, Error>(())
        })
        .unwrap();
    }
}

#[test]
fn home_rev8_migration_paginates_across_batches_and_fails_closed_on_corrupt_json() {
    let db = build_home_v6_fixture(6);
    let total_revisions = 25_u64;
    db.transaction::<_, sql::Error>(|tx| {
        tx.run("DELETE FROM home_settings", &[])?;
        for rev in 1..=total_revisions {
            let principal = format!("owner-{rev}");
            let doc = legacy_settings_with_removed_amp_fields(&[principal.as_str()]);
            tx.run(
                "INSERT INTO home_settings VALUES(?1,?2)",
                &[U64(rev), Text(&doc)],
            )?;
        }
        Ok(())
    })
    .unwrap();

    let home = Home::open(&db, "ignored-candidate-id", 1_000).unwrap();
    assert_eq!(home.schema_revision(), 8);
    db.transaction(|tx| {
        let tx = home.bind(tx)?;
        for rev in 1..=total_revisions {
            let doc = tx.settings_at(rev)?.expect("revision kept");
            assert_eq!(doc.principals, [format!("owner-{rev}")]);
            let tools = doc.line_tools.as_ref().unwrap();
            assert_eq!(tools.templates["coder"].mcp, ["amp"]);
            assert!(!tools.templates["coder"].exposure.contains_key("amp"));
        }
        Ok::<_, Error>(())
    })
    .unwrap();

    for (start_revision, bad_document) in [
        (6_u64, "{not-valid-json"),
        (7_u64, "[]"),
        (7_u64, r#"{"line_tools": 42}"#),
        (7_u64, r#"{"line_tools": {"templates": null}}"#),
        (
            7_u64,
            r#"{"line_tools": {"templates": {"coder": {"exposure": null}}}}"#,
        ),
        (
            7_u64,
            r#"{"line_tools": {"templates": {"coder": {"exposure": {"amp": "eager"}, "exposure": {"web": "eager"}}}}}"#,
        ),
    ] {
        let corrupt = build_home_v6_fixture(start_revision);
        corrupt
            .transaction::<_, sql::Error>(|tx| {
                if start_revision >= 7 {
                    for (_, ddl) in projects::V7_SCHEMA {
                        tx.run(ddl, &[])?;
                    }
                }
                tx.run(
                    "UPDATE home_settings SET document=?1 WHERE revision=?2",
                    &[Text(bad_document), U64(1)],
                )?;
                Ok(())
            })
            .unwrap();
        let before = snapshot(&corrupt);
        let Err(error) = Home::open(&corrupt, "ignored-id", 1_000) else {
            panic!("corrupt rev-{start_revision} row ({bad_document}) must fail Home::open");
        };
        assert!(
            matches!(error, Error::Json(_)),
            "expected Error::Json for {bad_document}, got {error:?}"
        );
        assert_eq!(
            snapshot(&corrupt),
            before,
            "corrupt row must roll back admission unchanged"
        );
    }
}

#[test]
fn decode_internal_settings_tolerates_only_retired_amp_keys_for_mixed_version_do_rollout() {
    use crate::hosted::cloud::line::cell_heap::CellHeap;
    use crate::hosted::cloud::line::tools::LineTools;
    use crate::hosted::line_settings::admit_hosted_settings;
    use plakd_wire_types::hosted_settings::HostedToolExposure;

    assert_eq!(decode_internal_settings("null").unwrap(), None);

    // Full legacy rev-7 Home `settingsAt` payload (all 4 retired keys + valid MCP `amp`).
    let legacy = legacy_settings_with_removed_amp_fields(&["owner"]);
    let decoded = decode_internal_settings(&legacy).unwrap().unwrap();
    assert_eq!(admit_hosted_settings(&decoded), Ok(()));
    let resolved = LineTools::resolve(
        decoded.line_tools.clone().unwrap(),
        &|_| None,
        CellHeap::default(),
    );
    assert!(resolved.is_ok(), "resolved failed: {:?}", resolved.err());
    assert_eq!(
        decoded.line_tools.as_ref().unwrap().templates["coder"].exposure,
        [
            ("mcp:amp".to_owned(), HostedToolExposure::Eager),
            ("web".to_owned(), HostedToolExposure::Deferred),
        ]
        .into()
    );

    // Rev-7 Home payload containing ONLY `exposure.amp` (no removed struct fields).
    let mut exposure_only = serde_json::to_value(tests::settings(&["owner"])).unwrap();
    exposure_only["line_tools"] = json!({
        "templates": {
            "coder": {
                "exposure": { "amp": "eager", "web": "eager" }
            }
        }
    });
    let decoded_exposure = decode_internal_settings(&exposure_only.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(admit_hosted_settings(&decoded_exposure), Ok(()));
    assert_eq!(
        decoded_exposure.line_tools.as_ref().unwrap().templates["coder"].exposure,
        [("web".to_owned(), HostedToolExposure::Eager)].into()
    );

    // Any OTHER unknown field must still be strictly refused, even alongside
    // retired Amp keys.
    let mut with_bogus: Value = serde_json::from_str(&legacy).unwrap();
    with_bogus["line_tools"]["unexpected_field"] = json!(true);
    assert!(decode_internal_settings(&with_bogus.to_string()).is_err());

    let mut with_bogus_template: Value = serde_json::from_str(&legacy).unwrap();
    with_bogus_template["line_tools"]["templates"]["coder"]["code_mode"] = json!(true);
    assert!(decode_internal_settings(&with_bogus_template.to_string()).is_err());

    // Duplicate `exposure` keys must fail closed rather than dropping a sibling
    // exposure entry when removing `amp` empties one of them.
    let duplicate_exposure = exposure_only.to_string().replace(
        r#""exposure":{"amp":"eager","web":"eager"}"#,
        r#""exposure":{"amp":"eager"},"exposure":{"web":"eager"}"#,
    );
    assert!(
        duplicate_exposure.contains(r#""exposure":{"amp":"eager"},"exposure":{"web":"eager"}"#)
    );
    assert!(decode_internal_settings(&duplicate_exposure).is_err());

    // Raw JSON containing the serde_json `$serde_json::private::RawValue` key
    // inside a string map survives scrubbing verbatim without raw_value mangling.
    let raw_key_payload = legacy.replace(
        r#""X-Workspace":"ws-1""#,
        r#""$serde_json::private::RawValue":"literal-value""#,
    );
    assert!(raw_key_payload.contains("$serde_json::private::RawValue"));
    let decoded_raw_key = decode_internal_settings(&raw_key_payload).unwrap().unwrap();
    assert_eq!(
        decoded_raw_key.line_tools.as_ref().unwrap().mcp["amp"]
            .headers
            .get("$serde_json::private::RawValue")
            .map(String::as_str),
        Some("literal-value")
    );
}

#[test]
fn home_rev6_migration_rolls_back_atomically_on_mid_migration_failure() {
    for fail_on in [
        "CREATE TABLE home_session_folder",
        "UPDATE home_settings SET document=?1 WHERE revision=?2",
    ] {
        let db = Arc::new(build_home_v6_fixture(6));
        db.transaction::<_, sql::Error>(|tx| {
            let legacy = legacy_settings_with_removed_amp_fields(&["owner"]);
            tx.run(
                "UPDATE home_settings SET document=?1 WHERE revision=?2",
                &[Text(&legacy), U64(1)],
            )?;
            Ok(())
        })
        .unwrap();
        let before = snapshot(&db);

        let faulty = FailOnSqlDb {
            inner: Arc::clone(&db),
            fail_on,
        };
        let Err(error) = Home::open(&faulty, "ignored-id", 1_000) else {
            panic!("mid-migration fault ({fail_on}) must fail Home::open");
        };
        assert!(
            matches!(error, Error::Sql(sql::Error::StorageFull)),
            "expected StorageFull on {fail_on}, got {error:?}"
        );
        assert!(!has_table(&db, "home_project"));
        assert!(!has_table(&db, "home_session_folder"));
        assert_eq!(snapshot(&db), before);

        // Without the fault, the same rev-6 fixture migrates cleanly to rev 8.
        let home = Home::open(db.as_ref(), "ignored-id", 1_500).unwrap();
        assert_eq!(
            (home.id(), home.schema_revision(), home.generation()),
            (HOME_ID, 8, 2)
        );
    }
}

#[test]
fn home_refuses_revisions_below_cut_floor_and_above_readable_unchanged() {
    for older in [5, 4, 1] {
        let db = build_home_v6_fixture(older);
        let before = snapshot(&db);
        let Err(refused) = Home::open(&db, "ignored-id", 1_000) else {
            panic!("revision {older} home must be refused");
        };
        assert!(
            matches!(
                refused,
                Error::Sql(sql::Error::OlderRevision {
                    stored,
                    supported: 6,
                }) if stored == older
            ),
            "revision {older}: unexpected {refused:?}"
        );
        assert_eq!(snapshot(&db), before, "revision {older} mutated database");
    }

    let newer_db = build_home_v6_fixture(9);
    let before = snapshot(&newer_db);
    let Err(refused) = Home::open(&newer_db, "ignored-id", 1_000) else {
        panic!("revision 9 home must be refused as newer");
    };
    assert!(
        matches!(
            refused,
            Error::Sql(sql::Error::NewerRevision {
                stored: 9,
                readable: 8,
            })
        ),
        "unexpected {refused:?}"
    );
    assert_eq!(snapshot(&newer_db), before);
}
