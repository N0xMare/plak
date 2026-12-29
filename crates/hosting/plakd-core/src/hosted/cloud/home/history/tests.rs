use rusqlite::Connection;
use serde_json::{Value, json};

use super::super::super::sql::Bind::Text;
use super::super::super::sql::{Database, NativeDatabase};
use super::super::super::{Result, Stream};
use super::super::{DirectoryProjection, Home, HomeTransaction};
use super::guard::admit as admit_query;
use super::*;

fn database() -> NativeDatabase {
    NativeDatabase::hosted(Connection::open_in_memory().unwrap())
}

fn write<T>(
    db: &NativeDatabase,
    home: &Home,
    run: impl FnOnce(HomeTransaction<'_, super::super::super::sql::NativeTransaction<'_>>) -> Result<T>,
) -> T {
    db.transaction(|tx| run(home.bind(tx)?)).unwrap()
}

fn project(
    tree: &str,
    session: &str,
    title: &str,
    workspace: &str,
    updated: u64,
) -> DirectoryProjection {
    DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{tree}"),
            dst: "home".into(),
        },
        revision: updated,
        body: Some(json!({
            "session": session, "title": title, "workspace": workspace,
            "runner": {"name": "mac", "runner_id": "m1", "workspace_root": workspace,
                       "workspace_cwd": workspace},
            "status": "idle", "archived": false, "created_at": 1_000, "updated_at": updated,
        })),
    }
}

fn entry(turn: &str, ord: u64, role: HistoryRole, text: &str, at: i64) -> HistoryEntry {
    HistoryEntry {
        turn_id: turn.into(),
        ord,
        role,
        text: text.into(),
        created_at: at,
    }
}

fn batch(tree: &str, entries: Vec<HistoryEntry>) -> HistoryBatch {
    HistoryBatch {
        tree: format!("tree:{tree}"),
        entries,
    }
}

fn call(db: &NativeDatabase, home: &Home, tool: &str, arguments: Value) -> HistoryToolReply {
    home.history_tool(
        db,
        &HistoryToolCall {
            tool: tool.into(),
            arguments,
        },
    )
    .unwrap()
}

fn ok(reply: HistoryToolReply) -> Value {
    match reply {
        HistoryToolReply::Ok(value) => value,
        HistoryToolReply::Error { code, message } => panic!("{code}: {message}"),
    }
}

fn refused(reply: HistoryToolReply) -> String {
    match reply {
        HistoryToolReply::Error { code, .. } => code,
        HistoryToolReply::Ok(value) => panic!("admitted: {value}"),
    }
}

fn query(db: &NativeDatabase, home: &Home, sql: &str) -> HistoryToolReply {
    call(db, home, "sessions_query", json!({ "sql": sql }))
}

fn count(db: &NativeDatabase, sql: &str) -> i64 {
    db.transaction(|tx| tx.optional(sql, &[], |row| Ok(row.text(0)?.parse::<i64>().unwrap())))
        .unwrap()
        .unwrap()
}

/// Two sessions: `alpha` in /work with three indexed entries, `beta` in
/// /other with one.
fn seeded() -> (NativeDatabase, Home) {
    let db = database();
    let home = Home::open(&db, "home", 0).unwrap();
    write(&db, &home, |tx| {
        tx.project_directory(&project(
            "t-alpha",
            "alpha",
            "Fix the login redirect",
            "/work",
            2_000,
        ))?;
        tx.project_directory(&project(
            "t-beta",
            "beta",
            "Benchmark parser",
            "/other",
            3_000,
        ))?;
        tx.index_history(&batch(
            "t-alpha",
            vec![
                entry(
                    "turn-1",
                    0,
                    HistoryRole::User,
                    "Why does the login redirect loop?",
                    10,
                ),
                entry(
                    "turn-1",
                    1,
                    HistoryRole::Assistant,
                    "The session cookie in src/auth/cookie.rs expires early.",
                    11,
                ),
                entry("turn-2", 2, HistoryRole::User, "  ", 12),
                entry(
                    "turn-2",
                    3,
                    HistoryRole::User,
                    "Check foo/bar:baz and a-b handling",
                    13,
                ),
            ],
        ))?;
        tx.index_history(&batch(
            "t-beta",
            vec![entry(
                "turn-9",
                0,
                HistoryRole::User,
                "Profile the café parser",
                20,
            )],
        ))?;
        Ok(())
    });
    (db, home)
}

#[test]
fn indexing_is_idempotent_bounded_and_redacted() {
    let (db, home) = seeded();
    assert_eq!(
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_turn"),
        4
    );
    let again = write(&db, &home, |tx| {
        tx.index_history(&batch(
            "t-alpha",
            vec![
                entry("turn-1", 0, HistoryRole::User, "a different replay", 10),
                entry(
                    "turn-3",
                    0,
                    HistoryRole::Assistant,
                    &"é".repeat(MAX_ENTRY_BYTES),
                    30,
                ),
                entry(
                    "turn-4",
                    0,
                    HistoryRole::User,
                    "key sk-abcdefghijklmnopqrstuvwxyz0123 leaked",
                    31,
                ),
            ],
        ))
    });
    assert_eq!(
        again, 2,
        "a replayed (tree, turn, ord) is not indexed twice"
    );
    assert_eq!(
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_fts"),
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_turn"),
    );
    let text = |turn: &str| {
        db.transaction(|tx| {
            tx.optional(
                "SELECT text FROM home_history_turn WHERE turn_id=?1 ORDER BY ord LIMIT 1",
                &[Text(turn)],
                |row| Ok(row.text(0)?.to_owned()),
            )
        })
        .unwrap()
        .unwrap()
    };
    assert_eq!(
        text("turn-1").len(),
        "Why does the login redirect loop?".len()
    );
    let long = text("turn-3");
    assert!(long.len() <= MAX_ENTRY_BYTES && long.len() > MAX_ENTRY_BYTES - 2);
    assert!(
        long.chars().all(|ch| ch == 'é'),
        "cut on a character boundary"
    );
    assert!(
        !text("turn-4").contains("sk-abc"),
        "credential-shaped text is redacted"
    );
    assert!(write(&db, &home, |tx| Ok(tx
        .index_history(&batch("", vec![]))
        .is_err())));
}

#[test]
fn search_matches_turns_and_titles_and_survives_punctuation() {
    let (db, home) = seeded();
    let search = |query: &str, workspace: Option<&str>| {
        ok(call(
            &db,
            &home,
            "sessions_search",
            json!({"query": query, "workspace": workspace}),
        ))
    };
    let cookie = search("cookie", None);
    let first = &cookie["matches"][0];
    assert_eq!(
        (&first["session_id"], &first["turn_id"], &first["role"]),
        (&json!("alpha"), &json!("turn-1"), &json!("assistant"))
    );
    assert!(first["snippet"].as_str().unwrap().contains("[cookie]"));
    // FTS5 syntax works, and so does text that is not valid FTS5.
    assert_eq!(
        search("login AND loop", None)["matches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search("redir*", None)["matches"].as_array().unwrap().len(),
        1
    );
    for literal in [
        "foo/bar:baz",
        "a-b",
        "src/auth/cookie.rs",
        "\"unbalanced",
        "AND",
        "*",
        "(",
        "NEAR(",
    ] {
        let reply = call(&db, &home, "sessions_search", json!({"query": literal}));
        assert!(
            matches!(reply, HistoryToolReply::Ok(_)),
            "{literal}: {reply:?}"
        );
    }
    assert_eq!(
        search("foo/bar:baz", None)["matches"][0]["turn_id"],
        "turn-2"
    );
    assert_eq!(
        search("CAFÉ", None)["matches"][0]["session_id"],
        "beta",
        "unicode61 folds case"
    );
    // Titles match too, as role "title".
    let titled = search("benchmark", None);
    assert_eq!(titled["matches"][0]["role"], "title");
    assert_eq!(titled["matches"][0]["session_id"], "beta");
    assert_eq!(search("cookie", Some("/other"))["matches"], json!([]));
    assert_eq!(
        refused(call(&db, &home, "sessions_search", json!({"query": " "}))),
        "invalid_arguments"
    );
}

#[test]
fn list_filters_orders_and_counts_indexed_turns() {
    let (db, home) = seeded();
    let names = |arguments: Value| {
        ok(call(&db, &home, "sessions_list", arguments))["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["session_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(json!({})), ["beta", "alpha"], "newest activity first");
    assert_eq!(names(json!({"workspace": "/work"})), ["alpha"]);
    assert_eq!(names(json!({"runner": "elsewhere"})), Vec::<String>::new());
    assert_eq!(names(json!({"limit": 1})), ["beta"]);
    let alpha = &ok(call(
        &db,
        &home,
        "sessions_list",
        json!({"workspace": "/work"}),
    ))["sessions"][0];
    assert_eq!(alpha["indexed_turns"], 3, "the blank entry was skipped");
    assert_eq!(
        (&alpha["runner"], &alpha["status"]),
        (&json!("mac"), &json!("idle"))
    );
    assert_eq!(
        (&alpha["created_at"], &alpha["updated_at"]),
        (&json!(1_000), &json!(2_000))
    );
    write(&db, &home, |tx| {
        tx.archive_session("beta", true, 50).map(drop)
    });
    assert_eq!(names(json!({})), ["alpha"]);
    assert_eq!(names(json!({"include_archived": true})), ["beta", "alpha"]);
    assert_eq!(
        refused(call(&db, &home, "sessions_list", json!({"limit": "many"}))),
        "invalid_arguments"
    );
    assert_eq!(
        refused(call(&db, &home, "sessions_nope", json!({}))),
        "unknown_tool"
    );
}

#[test]
fn read_pages_in_order_and_bounds_its_output() {
    let (db, home) = seeded();
    let read = |arguments: Value| ok(call(&db, &home, "sessions_read", arguments));
    let all = read(json!({"session": "alpha"}));
    assert_eq!(
        (&all["total_turns"], &all["truncated"]),
        (&json!(3), &json!(false))
    );
    let ords: Vec<_> = all["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["ord"].clone())
        .collect();
    assert_eq!(ords, [json!(0), json!(1), json!(3)]);
    let page = read(json!({"session": "alpha", "limit": 1, "offset": 1}));
    assert_eq!(page["turns"][0]["role"], "assistant");
    assert_eq!(page["offset"], 1);
    assert_eq!(
        read(json!({"session": "tree:t-alpha"}))["session_id"],
        "alpha"
    );
    assert_eq!(
        refused(call(
            &db,
            &home,
            "sessions_read",
            json!({"session": "missing"})
        )),
        "unknown_session"
    );
    // Twenty 16 KiB turns cannot all fit in one 64 KiB reply.
    write(&db, &home, |tx| {
        tx.index_history(&batch(
            "t-beta",
            (1..=20)
                .map(|ord| {
                    entry(
                        "big",
                        ord,
                        HistoryRole::Assistant,
                        &"w".repeat(MAX_ENTRY_BYTES),
                        100,
                    )
                })
                .collect(),
        ))
    });
    let big = read(json!({"session": "beta", "limit": 100}));
    assert_eq!(big["truncated"], true);
    assert!(big.to_string().len() <= MAX_OUTPUT_BYTES);
    assert!(big["turns"].as_array().unwrap().len() >= 3);
}

#[test]
fn deleting_a_session_deletes_its_history_and_refuses_late_batches() {
    let (db, home) = seeded();
    write(&db, &home, |tx| tx.delete_session("alpha", 100).map(drop));
    let tree_rows = |table: &str| {
        count(
            &db,
            &format!("SELECT CAST(count(*) AS TEXT) FROM {table} WHERE tree='tree:t-alpha'"),
        )
    };
    assert_eq!(
        (
            tree_rows("home_history_turn"),
            tree_rows("home_history_fts")
        ),
        (0, 0)
    );
    assert_eq!(
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_fts"),
        1
    );
    let late = write(&db, &home, |tx| {
        tx.index_history(&batch(
            "t-alpha",
            vec![entry("late", 0, HistoryRole::User, "late text", 1)],
        ))
    });
    assert_eq!((late, tree_rows("home_history_turn")), (0, 0));
    let cookie = ok(call(
        &db,
        &home,
        "sessions_search",
        json!({"query": "cookie"}),
    ));
    assert_eq!(cookie["matches"], json!([]));
}

#[test]
fn retention_prunes_the_oldest_rows_from_both_tables() {
    let db = database();
    let home = Home::open(&db, "home", 0).unwrap();
    let total = u64::try_from(MAX_HISTORY_ROWS).unwrap() + 37;
    write(&db, &home, |tx| {
        tx.project_directory(&project("t", "s", "t", "/w", 1))?;
        for chunk in (0..total).collect::<Vec<_>>().chunks(MAX_BATCH_ENTRIES) {
            let entries = chunk
                .iter()
                .map(|&ord| entry("turn", ord, HistoryRole::User, &format!("word{ord}"), 1))
                .collect();
            tx.index_history(&batch("t", entries))?;
        }
        Ok(())
    });
    assert_eq!(
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_turn"),
        MAX_HISTORY_ROWS
    );
    assert_eq!(
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_fts"),
        MAX_HISTORY_ROWS
    );
    assert_eq!(
        count(&db, "SELECT CAST(min(ord) AS TEXT) FROM home_history_turn"),
        37
    );
    let search = |word: &str| {
        ok(call(&db, &home, "sessions_search", json!({"query": word})))["matches"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!((search("word36"), search("word37")), (0, 1));
}

#[test]
fn query_refuses_cartesian_and_non_unique_joins_before_execution() {
    let (db, home) = seeded();
    let p300 = (0..300)
        .map(|i| format!("'p{i}'"))
        .collect::<Vec<_>>()
        .join(",");
    let n300 = (0..300)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let in_join_bomb = format!(
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b \
         ON b.tree IN (a.tree,0,1,2,3,4) AND b.turn_id IN ({p300}) AND b.ord IN ({n300})"
    );
    let over_cap_in = format!(
        "SELECT count(*) FROM sessions_v WHERE session_id IN ({})",
        (0..33)
            .map(|i| format!("'s{i}'"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let or_join_bomb = format!(
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b ON \
         (b.tree=a.tree OR b.tree='0' OR b.tree='1') AND ({}) AND ({})",
        (0..15)
            .map(|i| format!("b.turn_id='p{i}'"))
            .collect::<Vec<_>>()
            .join(" OR "),
        (0..15)
            .map(|i| format!("b.ord={i}"))
            .collect::<Vec<_>>()
            .join(" OR "),
    );
    let over_cap_or = format!(
        "SELECT count(*) FROM sessions_v WHERE {}",
        (0..34)
            .map(|i| format!("session_id='s{i}'"))
            .collect::<Vec<_>>()
            .join(" OR ")
    );
    for sql in [
        "SELECT count(*) FROM history_turns_v a, history_turns_v b, history_turns_v c",
        "SELECT count(*) FROM history_turns_v a CROSS JOIN history_turns_v b",
        "SELECT count(*) FROM history_turns_v a CROSS JOIN history_turns_v b WHERE a.id > 0",
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(tree)",
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(role)",
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(tree) JOIN history_turns_v c USING(tree)",
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(role) JOIN history_turns_v c USING(role)",
        "SELECT a.tree FROM history_turns_v a WHERE EXISTS (SELECT 1 FROM history_turns_v b \
         WHERE b.role=a.role UNION ALL SELECT 1)",
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b \
         ON b.tree IN (a.tree, 'other') AND b.turn_id = a.turn_id AND b.ord = a.ord",
        "SELECT count(*) FROM sessions_v a JOIN sessions_v b ON b.tree IN (a.tree, 'other')",
        "SELECT count(*) FROM history_turns_v a LEFT JOIN history_turns_v o \
         ON o.tree IN (a.tree, 'other') AND o.turn_id = a.turn_id AND o.ord = a.ord",
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b \
         ON (b.tree = a.tree OR b.tree = 'other') AND b.turn_id = a.turn_id AND b.ord = a.ord",
        in_join_bomb.as_str(),
        over_cap_in.as_str(),
        or_join_bomb.as_str(),
        over_cap_or.as_str(),
    ] {
        assert_eq!(refused(query(&db, &home, sql)), "query_refused", "{sql}");
    }
    let single_in = query(
        &db,
        &home,
        "SELECT session_id FROM sessions_v WHERE session_id IN ('alpha', 'beta') ORDER BY session_id",
    );
    assert_eq!(ok(single_in)["rows"], json!([["alpha"], ["beta"]]));
    let single_or = query(
        &db,
        &home,
        "SELECT session_id FROM sessions_v WHERE session_id = 'alpha' OR session_id = 'beta' ORDER BY session_id",
    );
    assert_eq!(ok(single_or)["rows"], json!([["alpha"], ["beta"]]));
    let indexed = query(
        &db,
        &home,
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b ON b.id=a.id",
    );
    assert_eq!(ok(indexed)["rows"], json!([[4]]));
    let unique = query(
        &db,
        &home,
        "SELECT count(*) FROM history_turns_v a JOIN history_turns_v b USING(tree,turn_id,ord)",
    );
    assert_eq!(ok(unique)["rows"], json!([[4]]));
}

#[test]
fn query_reads_the_allowlisted_views_with_row_and_byte_caps() {
    let (db, home) = seeded();
    let rows = |sql: &str| ok(query(&db, &home, sql));
    let joined = rows(
        "SELECT s.session_id, count(t.id) AS turns FROM sessions_v s \
         JOIN history_turns_v t ON t.tree = s.tree GROUP BY s.session_id ORDER BY s.session_id;",
    );
    assert_eq!(joined["columns"], json!(["session_id", "turns"]));
    assert_eq!(joined["rows"], json!([["alpha", 3], ["beta", 1]]));
    let recent = rows(
        "SELECT s.session_id, t.created_at FROM sessions_v s JOIN history_turns_v t \
         ON t.tree = s.tree ORDER BY t.created_at DESC LIMIT 20",
    );
    assert_eq!(
        recent["rows"],
        json!([["beta", 20], ["alpha", 13], ["alpha", 11], ["alpha", 10]])
    );
    let counts =
        rows("SELECT count(*) FROM sessions_v UNION ALL SELECT count(*) FROM history_turns_v");
    assert_eq!(counts["rows"], json!([[2], [4]]));
    let fts = rows(
        "select t.turn_id from home_history_fts join history_turns_v t \
         on t.id = home_history_fts.rowid where home_history_fts match 'cookie'",
    );
    assert_eq!(fts["rows"], json!([["turn-1"]]));
    let cte = rows(
        "-- a comment\nWITH recent(id) AS (SELECT id FROM history_turns_v WHERE created_at > 10) \
         /* and another */ SELECT count(*) FROM recent",
    );
    assert_eq!(cte["rows"], json!([[3]]));
    // Internal Home table names are refused even as CTE names (defense in depth).
    assert_eq!(
        refused(query(
            &db,
            &home,
            "WITH home_settings AS (SELECT 1 AS harmless) SELECT * FROM home_settings",
        )),
        "query_refused"
    );
    // Row cap.
    write(&db, &home, |tx| {
        tx.index_history(&batch(
            "t-beta",
            (1..=250)
                .map(|ord| entry("many", ord, HistoryRole::User, "row", 1))
                .collect(),
        ))
    });
    let capped = rows("SELECT id FROM history_turns_v");
    assert_eq!(
        (&capped["row_count"], &capped["truncated"]),
        (&json!(MAX_QUERY_ROWS), &json!(true))
    );
    // Byte cap.
    write(&db, &home, |tx| {
        tx.index_history(&batch(
            "t-beta",
            (1..=10)
                .map(|ord| {
                    entry(
                        "wide",
                        ord,
                        HistoryRole::User,
                        &"x".repeat(MAX_ENTRY_BYTES),
                        1,
                    )
                })
                .collect(),
        ))
    });
    let wide = rows("SELECT text FROM history_turns_v WHERE turn_id = 'wide'");
    assert_eq!(wide["truncated"], true);
    assert!(wide.to_string().len() <= MAX_OUTPUT_BYTES);
    assert!(wide["row_count"].as_u64().unwrap() >= 1);
    // An engine error is a refusal, not a failed tool.
    assert_eq!(
        refused(query(&db, &home, "SELECT nope FROM sessions_v")),
        "query_failed"
    );
}

#[test]
fn query_refuses_every_write_secret_table_and_bypass() {
    let (db, home) = seeded();
    let attacks = [
        "",
        "   ",
        "SELECT * FROM home_settings",
        "SELECT pin FROM home_runner_pin",
        "SELECT * FROM home_identity",
        "SELECT row FROM home_directory",
        "SELECT * FROM home_new_session",
        "SELECT * FROM home_stop_session",
        "SELECT * FROM home_blob",
        "SELECT 1 AS home_wire_ticket",
        "SELECT 1 AS home_wire_upload",
        "SELECT 1 AS home_mcp_listing",
        "SELECT * FROM home_session_override",
        "SELECT * FROM home_usage_event",
        "SELECT * FROM home_history_turn",
        "SELECT * FROM object_protocol_outbox",
        "SELECT * FROM cloud_admission",
        "SELECT * FROM home_history_fts_content",
        "SELECT sql FROM sqlite_master",
        "SELECT sql FROM SQLITE_SCHEMA",
        "SELECT * FROM sqlite_temp_master",
        "SELECT * FROM \"sqlite_master\"",
        "SELECT * FROM \"home_settings\"",
        "SELECT * FROM [home_settings]",
        "SELECT * FROM `home_settings`",
        "SELECT * FROM 'home_settings'",
        "SELECT * FROM HOME_SETTINGS",
        "SELECT * FROM \"home\"\"settings\"",
        "SELECT * FROM main.sessions_v",
        "SELECT * FROM main.home_settings",
        "SELECT * FROM/**/home_settings",
        "SELECT * FROM sessions_v/* */,home_settings",
        "SELECT * FROM sessions_v, home_settings",
        "SELECT * FROM sessions_v JOIN home_settings ON 1",
        "SELECT * FROM sessions_v s JOIN history_turns_v t ON t.tree = s.tree, home_runner_pin",
        "SELECT * FROM (sessions_v, home_settings)",
        "SELECT * FROM (SELECT * FROM home_settings)",
        "SELECT (SELECT document FROM home_settings) FROM sessions_v",
        "SELECT * FROM sessions_v WHERE tree IN home_directory",
        "SELECT * FROM sessions_v WHERE tree IN 'home_directory'",
        "SELECT * FROM sessions_v WHERE EXISTS (SELECT 1 FROM home_runner_pin)",
        "SELECT * FROM sessions_v UNION SELECT revision, document, 1, 1, 1, 1, 1, 1, 1 FROM home_settings",
        "WITH x AS (SELECT * FROM home_settings) SELECT * FROM x",
        "WITH sessions_v AS (SELECT * FROM home_settings) SELECT * FROM sessions_v",
        "WITH x AS (SELECT * FROM x) SELECT * FROM x",
        "WITH x AS (SELECT * FROM y), y AS (SELECT 1) SELECT * FROM x",
        "WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM x) SELECT n FROM x",
        "SELECT 1; DROP TABLE home_settings",
        "SELECT 1;SELECT * FROM home_settings",
        "SELECT 1 -- ;\n; DELETE FROM home_history_turn",
        "SELECT 1 /* ; */ ; SELECT 2",
        "SELECT 1 /* unterminated",
        "SELECT '; unterminated",
        "PRAGMA table_info(home_settings)",
        "SELECT * FROM pragma_table_info('home_settings')",
        "SELECT name FROM pragma_table_list",
        "ATTACH DATABASE 'x' AS x",
        "SELECT 1 FROM sessions_v; ATTACH 'x' AS y",
        "INSERT INTO home_history_turn VALUES(1,'t','t',1,'user','x',1)",
        "DELETE FROM home_history_turn",
        "UPDATE home_settings SET document='{}'",
        "REPLACE INTO home_settings VALUES(1, '{}')",
        "DROP VIEW sessions_v",
        "CREATE TABLE x(a)",
        "ALTER TABLE home_settings RENAME TO x",
        "VACUUM",
        "REINDEX",
        "ANALYZE",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT a",
        "RELEASE a",
        "DETACH x",
        "EXPLAIN SELECT 1",
        "VALUES(1)",
        "WITH x AS (SELECT 1) DELETE FROM home_history_turn",
        "WITH x AS (SELECT 1) INSERT INTO home_history_fts(home_history_fts) VALUES('delete-all')",
        "SELECT load_extension('x')",
        "SELECT sqlite_version()",
        "SELECT * FROM json_each('[1]')",
        "SELECT * FROM home_history_fts('cookie')",
        "SELECT * FROM generate_series(1, 10)",
        "SELECT randomblob(1000000000)",
        "SELECT zeroblob(1000000000)",
        "SELECT printf('%.*c', 1000000000, 'x')",
        "SELECT group_concat(text) FROM history_turns_v",
        "SELECT * FROM sessions_v WHERE session_id = ?",
        "SELECT * FROM sessions_v WHERE session_id = :id",
        "SELECT * FROM sessions_v WHERE session_id = $id",
        "SELECT a.id FROM history_turns_v a, history_turns_v b, history_turns_v c, \
         history_turns_v d, history_turns_v e, history_turns_v f, history_turns_v g",
        "SELECT * FROM",
        "SELECT * FROM sessions_v WHERE (",
        "SELECT * FROM sessions_v)",
        // Fable 5.2 security review regressions:
        // 1. `window` used as a table alias before a comma join
        "SELECT document FROM sessions_v window, home_settings",
        "SELECT name FROM sessions_v window, sqlite_schema",
        // 2. UTF-8 BOM / non-ASCII prefix hiding SQL keywords or table names
        "SELECT document \u{FEFF}FROM home_settings",
        "SELECT 1 FROM \u{FEFF}home_settings",
        "SELECT * FROM \"home\u{FEFF}_settings\"",
        // 3. CTE shadowing an allowlisted relation to recurse without RECURSIVE
        "WITH history_turns_v(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM history_turns_v) SELECT * FROM history_turns_v",
        "WITH sessions_v AS (SELECT 1) SELECT * FROM sessions_v",
        // 4. Disallowed scalar functions / memory bombs (including after WITH comma)
        "SELECT hex('abc')",
        "WITH a AS (SELECT 1) SELECT 1, hex('abc') FROM sessions_v",
        "SELECT char(65)",
        // 5. Cross-joined VALUES bypassing MAX_RELATIONS
        "SELECT 1 FROM (VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1)),(VALUES(1))",
        // 6. Wildcard column bombs
        "SELECT *,*,*,*,*,*,*,*,* FROM sessions_v",
        // 7. Defense-in-depth internal table denylist
        "SELECT * FROM home_runner_pin",
        "SELECT * FROM home_history_fts_data",
        "SELECT * FROM object_protocol_inbox",
    ];
    for attack in attacks {
        assert_eq!(
            refused(query(&db, &home, attack)),
            "query_refused",
            "{attack:?}"
        );
    }
    // Refused by name, wherever the name stands, not only as a relation.
    for table in ["home_project", "home_session_folder"] {
        assert_eq!(
            guard::admit(&format!("SELECT {table} FROM sessions_v")),
            Err(format!("`{table}` is not allowed"))
        );
    }
    let long = format!("SELECT '{}' FROM sessions_v", "x".repeat(MAX_QUERY_BYTES));
    assert_eq!(refused(query(&db, &home, &long)), "query_refused");
    // Nothing changed.
    assert_eq!(
        count(&db, "SELECT CAST(count(*) AS TEXT) FROM home_history_turn"),
        4
    );
    // Names in string literals and comments are only text.
    let quoted = ok(query(
        &db,
        &home,
        "SELECT 'DROP TABLE home_settings; sqlite_master' AS s -- home_settings\nFROM sessions_v LIMIT 1;",
    ));
    assert_eq!(
        quoted["rows"],
        json!([["DROP TABLE home_settings; sqlite_master"]])
    );
}

#[test]
fn the_guard_runs_exactly_the_tokens_it_checked() {
    assert_eq!(
        admit_query("select /* x */ 1--y\n;").unwrap().sql,
        "select 1",
        "comments and the trailing semicolon are dropped"
    );
    assert_eq!(
        admit_query("SELECT 1 - -1").unwrap().sql,
        "SELECT 1 - - 1",
        "no comment is formed"
    );
    assert_eq!(
        admit_query("SELECT CASE WHEN 1 THEN 'a' END, x'00', 1.5e3, 0x1F")
            .unwrap()
            .sql,
        "SELECT CASE WHEN 1 THEN 'a' END , x'00' , 1.5e3 , 0x1F"
    );
    // `IS DISTINCT FROM` is a comparison operator, not a `FROM` clause.
    assert!(
        admit_query("SELECT session_id FROM sessions_v WHERE title IS DISTINCT FROM 'other'")
            .is_ok()
    );
}

#[test]
fn sessions_query_zero_rows_with_many_wide_columns_terminates_and_truncates() {
    let db = database();
    let home = Home::open(&db, "h1", 0).unwrap();
    // 70 columns with zero rows exercises the 64-column cap without hanging.
    let many_cols = (0..70)
        .map(|i| format!("1 AS c{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT {many_cols} FROM sessions_v WHERE 0");
    let reply = ok(query(&db, &home, &sql));
    assert_eq!(reply["row_count"], 0);
    assert_eq!(reply["truncated"], true);
    assert_eq!(reply["columns"].as_array().unwrap().len(), 64);

    // Wide column names (> 128 bytes) are truncated cleanly too.
    let wide_cols = (0..10)
        .map(|i| format!("1 AS \"c{i}_{}\"", "a".repeat(200)))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT {wide_cols} FROM sessions_v WHERE 0");
    let reply = ok(query(&db, &home, &sql));
    assert_eq!(reply["row_count"], 0);
    assert_eq!(reply["truncated"], true);
    let columns = reply["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 10);
    assert!(columns.iter().all(|c| c.as_str().unwrap().len() <= 128));
}
