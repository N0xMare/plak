use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn reference() -> TestResult<Connection> {
    let c = Connection::open_in_memory()?;
    c.execute_batch(SCHEMA)?;
    Ok(c)
}

fn plan(c: &Connection, sql: &str) -> TestResult<Vec<String>> {
    let mut statement = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let unbound = std::iter::repeat_n(rusqlite::types::Null, statement.parameter_count());
    let details = statement
        .query_map(rusqlite::params_from_iter(unbound), |row| {
            row.get::<_, String>(3)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(details)
}

fn scans(details: &[String]) -> Vec<&String> {
    details.iter().filter(|d| d.starts_with("SCAN")).collect()
}

/// SQLite checks every child table on each parent-key DELETE or UPDATE. Each
/// such probe is a lookup on the child columns; without an index whose
/// leading columns cover them it is a full scan of the child per parent row.
#[test]
fn every_foreign_key_child_probe_searches_an_index() -> TestResult {
    let c = reference()?;
    let tables = c
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut probes = 0;
    let mut unindexed = Vec::new();
    for table in tables {
        let mut keys = BTreeMap::<i64, Vec<String>>::new();
        let mut statement =
            c.prepare("SELECT id, \"from\" FROM pragma_foreign_key_list(?1) ORDER BY id, seq")?;
        let rows = statement.query_map([&table], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (key, column) = row?;
            keys.entry(key).or_default().push(column);
        }
        for columns in keys.into_values() {
            let predicate = columns
                .iter()
                .map(|column| format!("{column}=?"))
                .collect::<Vec<_>>()
                .join(" AND ");
            let details = plan(&c, &format!("SELECT 1 FROM {table} WHERE {predicate}"))?;
            probes += 1;
            if details.iter().any(|d| !d.starts_with("SEARCH")) {
                unindexed.push(format!("{table}({}): {details:?}", columns.join(",")));
            }
        }
    }
    assert!(probes >= 20, "schema foreign keys not enumerated: {probes}");
    assert!(
        unindexed.is_empty(),
        "unindexed FK children: {unindexed:#?}"
    );
    Ok(())
}

#[test]
fn prune_candidate_query_probes_only_indexes() -> TestResult {
    let c = reference()?;
    let details = plan(&c, ops::PRUNE_CANDIDATES)?;
    assert!(
        scans(&details).is_empty(),
        "prune candidates scan: {details:#?}"
    );
    for index in [
        "checkpoints_branch_revision",
        "fork_receipts_source",
        "fork_receipts_target",
        "checkpoints_fork",
        "branches_fork",
        "checkpoints_parent",
    ] {
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("SEARCH") && d.contains(&format!(" {index} "))),
            "{index} not probed: {details:#?}"
        );
    }
    Ok(())
}

#[test]
fn session_delete_scopes_its_per_session_rows_by_index() -> TestResult {
    let c = reference()?;
    let statements = [ops::SESSION_FOREIGN_DEPENDENCY]
        .into_iter()
        .chain(ops::SESSION_ROW_DELETES)
        .chain([
            "DELETE FROM checkpoints WHERE session_id=?1",
            "DELETE FROM sessions WHERE session_id=?1",
        ]);
    for statement in statements {
        let details = plan(&c, statement)?;
        assert!(
            scans(&details).is_empty(),
            "{statement} scans: {details:#?}"
        );
    }
    Ok(())
}
