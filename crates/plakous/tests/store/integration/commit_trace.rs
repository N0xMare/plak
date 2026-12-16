//! Process-isolated contracts: environment controls never mutate the test runner.

#![allow(
    clippy::expect_used,
    reason = "child fixtures fail at exact assertion sites"
)]

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use plakous::sessions::test_support::commit_trace::{KILL_ENV, TRACE_ENV, install, label};
use rusqlite::Connection;
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;
const CHILD_ENV: &str = "PLAK_SW1_TRACE_CHILD";
const ROOT_ENV: &str = "PLAK_SW1_TRACE_ROOT";

fn database(root: &Path, name: &str) -> rusqlite::Result<Connection> {
    let connection = Connection::open(root.join(format!("{name}.sqlite3")))?;
    connection.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
         CREATE TABLE a(id INTEGER PRIMARY KEY, value TEXT);
         CREATE TABLE b(id INTEGER PRIMARY KEY);
         CREATE TABLE w(id TEXT PRIMARY KEY) WITHOUT ROWID;",
    )?;
    Ok(connection)
}

fn child(
    mode: &str,
    kill: Option<&str>,
    traced: bool,
) -> Result<(tempfile::TempDir, Output), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", "commit_trace::child_entry", "--nocapture"])
        .env(CHILD_ENV, mode)
        .env(ROOT_ENV, root.path())
        .env_remove(TRACE_ENV)
        .env_remove(KILL_ENV);
    if traced {
        command.env(TRACE_ENV, root.path().join("trace.jsonl"));
    }
    if let Some(kill) = kill {
        command.env(KILL_ENV, kill);
    }
    let output = command.output()?;
    Ok((root, output))
}

fn successful(output: &Output) {
    assert!(output.status.success(), "child failed: {output:?}");
}

fn lines(root: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    fs::read_to_string(root.join("trace.jsonl"))?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

#[test]
fn inert_without_env_preserves_hooks_and_ignores_kill() -> TestResult {
    let (root, output) = child("inert", Some("runtime:1"), false)?;
    successful(&output);
    assert!(!root.path().join("trace.jsonl").exists());
    Ok(())
}

#[test]
fn trace_json_lines_have_sorted_tables_and_global_and_store_ordinals() -> TestResult {
    let (root, output) = child("format", None, true)?;
    successful(&output);
    let lines = lines(root.path())?;
    assert_eq!(lines.len(), 4);
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line.as_object().expect("object").len(), 9);
        assert_eq!(line["ordinal"], index + 1);
        assert_eq!(line["indexed"], true);
        assert_eq!(line["classes"], serde_json::json!([]));
        assert_eq!(line["retired"], 0);
    }
    assert_eq!(lines[0]["tables"], serde_json::json!(["a", "b"]));
    assert_eq!(lines[0]["label"], "quote\"\\\n");
    assert_eq!(lines[0]["store"], "runtime");
    assert_eq!(lines[0]["store_index"], 1);
    assert_eq!(lines[0]["store_ordinal"], 1);
    assert_eq!(lines[1]["store_index"], 2);
    assert_eq!(lines[1]["store_ordinal"], 2);
    assert_eq!(lines[2]["store"], "product");
    assert_eq!(lines[2]["store_index"], 1);
    assert_eq!(lines[2]["store_ordinal"], 1);
    assert_eq!(lines[3]["store"], "tree");
    assert_eq!(lines[3]["store_index"], 1);
    assert_eq!(lines[3]["store_ordinal"], 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn kill_at_k_fsyncs_the_line_and_leaves_exactly_k_durable_writes() -> TestResult {
    use std::os::unix::process::ExitStatusExt as _;
    for k in [1_u64, 2, 17] {
        let (root, output) = child("two_stores", Some(&format!("runtime:{k}")), true)?;
        assert_eq!(output.status.signal(), Some(9), "{output:?}");
        let lines = lines(root.path())?;
        assert_eq!(lines.len(), usize::try_from(k)?);
        assert_eq!(lines.last().expect("last")["ordinal"], k);
        let mut durable = 0;
        for name in ["left", "right"] {
            let connection = Connection::open(root.path().join(format!("{name}.sqlite3")))?;
            durable +=
                connection.query_row("SELECT count(*) FROM a", [], |r| r.get::<_, i64>(0))?;
        }
        assert_eq!(durable, i64::try_from(k)?);
    }
    Ok(())
}

#[test]
fn child_entry() -> TestResult {
    let Ok(mode) = std::env::var(CHILD_ENV) else {
        return Ok(());
    };
    let root = std::env::var_os(ROOT_ENV).ok_or("root")?;
    let root = Path::new(&root);
    match mode.as_str() {
        "inert" => {
            let mut connection = database(root, "inert")?;
            let calls = Arc::new(AtomicU64::new(0));
            let hook_calls = calls.clone();
            connection.commit_hook(Some(move || {
                hook_calls.fetch_add(1, Ordering::Relaxed);
                false
            }))?;
            assert!(!install(&mut connection, "runtime")?);
            connection.execute("INSERT INTO a(value) VALUES ('one')", [])?;
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
        "format" => run_format(root)?,
        "two_stores" => run_two_stores(root)?,
        _ => return Err("unknown child mode".into()),
    }
    Ok(())
}

fn run_format(root: &Path) -> TestResult {
    let mut runtime = database(root, "runtime")?;
    install(&mut runtime, "runtime")?;
    {
        let _label = label("quote\"\\\n");
        runtime.execute_batch("BEGIN; INSERT INTO b DEFAULT VALUES; INSERT INTO a DEFAULT VALUES; INSERT INTO w VALUES ('hidden'); COMMIT;")?;
    }
    runtime.execute("INSERT INTO a DEFAULT VALUES", [])?;
    for name in ["product", "tree"] {
        let mut connection = database(root, name)?;
        install(&mut connection, name)?;
        connection.execute("INSERT INTO a DEFAULT VALUES", [])?;
    }
    Ok(())
}

fn run_two_stores(root: &Path) -> TestResult {
    let connections = [database(root, "left")?, database(root, "right")?];
    let barrier = Arc::new(Barrier::new(2));
    let workers: Vec<_> = connections
        .into_iter()
        .map(|mut connection| {
            let barrier = barrier.clone();
            std::thread::spawn(move || -> rusqlite::Result<()> {
                install(&mut connection, "runtime")?;
                barrier.wait();
                for _ in 0..128 {
                    let _label = label("commit");
                    connection.execute("INSERT INTO a DEFAULT VALUES", [])?;
                }
                Ok(())
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("worker")?;
    }
    Ok(())
}
