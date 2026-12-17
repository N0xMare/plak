//! Deterministic JSONL workloads for row-store growth, restart and exact reads.

#![allow(
    clippy::expect_used,
    clippy::print_stdout,
    reason = "benchmark fixtures fail at exact assertions"
)]

use std::error::Error;
use std::fs;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::Instant;

use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous_agent::internal::rows::{
    Commit, Committed, ItemsRead, NewSession, ROW_FORMAT_EPOCH, ROW_SCHEMA_REVISION, RootId,
    RowDelta, RowStore, RowTarget, RowsAt, RowsRead, SegmentRow,
};
use plakous_agent::internal::{CommandId, FeedFact, FeedHeadKind, LineOrigin, RuntimeDurability};
use plakous_model::{
    Actor, ContentBlock, ConversationItem, Digest, DigestDomain, HistorySegment,
    HistorySegmentKind, Provenance, TextBlock, Timestamp,
};
use serde_json::{Value, json};

mod branch_reads;

const SCHEMA: &str = "plakous.perf-store.v7";
const FIXTURE: &str = "linear-row-commit-trace-v1";
const BASELINE: &str = "unratified-raw-distribution-v1";
const DEFAULT_TURN_SWEEP: &[u64] = &[32, 64, 128];
const SMALL_TURN_SWEEP: &[u64] = &[4, 8];
const LONG_TURN_SWEEP: &[u64] = &[1_024];

type BenchResult<T> = Result<T, Box<dyn Error>>;

struct Database {
    _directory: tempfile::TempDir,
    path: PathBuf,
}

impl Database {
    fn new() -> BenchResult<Self> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("sessions.sqlite3");
        Ok(Self {
            _directory: directory,
            path,
        })
    }

    fn open(&self) -> BenchResult<SqliteRowStore> {
        Ok(SqliteRowStore::open(
            &self.path,
            MemoryStoreLimits::default(),
        )?)
    }

    fn storage_bytes(&self) -> BenchResult<u64> {
        let mut wal = self.path.as_os_str().to_os_string();
        wal.push("-wal");
        let wal_bytes = match fs::metadata(wal) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        Ok(fs::metadata(&self.path)?.len() + wal_bytes)
    }
}

enum Workload {
    Sweep,
    LargeStoreAdmission,
    ColdLineage,
    BranchReads,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> BenchResult<()> {
    let mut turn_sweep = DEFAULT_TURN_SWEEP;
    let mut dry_run = false;
    let mut workload = Workload::Sweep;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--small" => turn_sweep = SMALL_TURN_SWEEP,
            "--long" => turn_sweep = LONG_TURN_SWEEP,
            "--dry-run" => dry_run = true,
            "--large-store-admission" => workload = Workload::LargeStoreAdmission,
            "--cold-lineage" => workload = Workload::ColdLineage,
            "--branch-reads" => workload = Workload::BranchReads,
            "--bench" => {}
            "--restart-probe" => {
                let path = arguments
                    .next()
                    .ok_or("--restart-probe requires a database path")?;
                let turns = arguments
                    .next()
                    .ok_or("--restart-probe requires a turn count")?
                    .parse()?;
                return run_sqlite_restart_probe(Path::new(&path), turns).await;
            }
            _ => return Err(format!("unknown perf-store argument: {argument}").into()),
        }
    }
    let fixture = match workload {
        Workload::Sweep => FIXTURE,
        Workload::LargeStoreAdmission => "large-store-admission",
        Workload::ColdLineage => "cold-lineage",
        Workload::BranchReads => "branch-reads",
    };
    emit_metadata(fixture, turn_sweep, dry_run);
    if dry_run {
        println!(
            "{}",
            json!({
                "schema": SCHEMA, "kind": "dry-run", "fixture": fixture, "turn_sweep": turn_sweep,
            })
        );
        return Ok(());
    }
    match workload {
        Workload::LargeStoreAdmission => return run_large_store_admission().await,
        Workload::ColdLineage => return branch_reads::cold_lineage().await,
        Workload::BranchReads => return branch_reads::run().await,
        Workload::Sweep => {}
    }
    for &turns in turn_sweep {
        let memory = run_trace(turns, None).await?;
        let database = Database::new()?;
        let sqlite = run_trace(turns, Some(&database)).await?;
        assert_eq!(memory, sqlite);
        println!(
            "{}",
            json!({
                "schema": SCHEMA, "kind": "comparison", "fixture": FIXTURE, "turns": turns,
                "same_final_head": memory.head == sqlite.head, "same_feed_sequence": memory.seq == sqlite.seq,
            })
        );
        emit_restart_probe(&database.path, turns)?;
    }
    Ok(())
}

fn emit_metadata(workload: &str, turn_sweep: &[u64], dry_run: bool) {
    let rustc_vv = command_output("rustc", &["-Vv"]);
    let git_status = git_output(&["status", "--porcelain=v1"]);
    let host_id = perf_host_id();
    println!(
        "{}",
        json!({
            "schema": SCHEMA,
            "kind": "metadata",
            "fixture": workload,
            "runtime_epoch": ROW_FORMAT_EPOCH,
            "schema_revision": ROW_SCHEMA_REVISION,
            "host": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "family": std::env::consts::FAMILY,
                "available_parallelism": std::thread::available_parallelism().map(usize::from).ok(),
                "host_id": host_id,
            },
            "toolchain": {
                "rustc_vv": rustc_vv,
                "cargo_v": command_output("cargo", &["-V"]),
                "sqlite": rusqlite::version(),
            },
            "target": rustc_host(&rustc_vv),
            "cargo": {
                "package": "plakous",
                "bench": "perf_store",
                "features": ["sessions-sqlite", "test-support"],
                "debug_assertions": cfg!(debug_assertions),
            },
            "source": {
                "git_commit": git_output(&["rev-parse", "HEAD"]),
                "git_dirty": git_status.as_ref().map(|status| !status.is_empty()),
                "worktree_status_digest": git_status.as_deref().and_then(command_bytes_digest),
                "tracked_worktree_patch_digest": git_stdout_digest(&["diff", "--binary", "HEAD"]),
                "non_ignored_worktree_content_closure": worktree_content_closure_metadata(),
                "benchmark_source_git_blob": git_output(&["hash-object", "crates/plakous/benches/perf_store.rs"]),
                "branch_reads_git_blob": git_output(&["hash-object", "crates/plakous/benches/branch_reads/mod.rs"]),
                "workspace_manifest_git_blob": git_output(&["hash-object", "Cargo.toml"]),
                "package_manifest_git_blob": git_output(&["hash-object", "crates/plakous/Cargo.toml"]),
                "cargo_lock_git_blob": git_output(&["hash-object", "Cargo.lock"]),
            },
            "baseline_identity": BASELINE,
            "turn_sweep": turn_sweep,
            "dry_run": dry_run,
            "samples": "SQLite in memory or on disk; commit latency excludes request construction and file measurements",
            "cold_warm_rule": "each scale starts fresh; cold reads follow reopening the database, not eviction of the OS cache",
        })
    );
}

fn perf_host_id() -> String {
    let value = std::env::var("PLAKOUS_PERF_HOST_ID")
        .expect("PLAKOUS_PERF_HOST_ID must identify the benchmark host");
    assert!(
        is_stable_host_id(&value),
        "PLAKOUS_PERF_HOST_ID must be a stable, non-placeholder host identifier"
    );
    value
}

fn is_stable_host_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (3..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !matches!(
            value.to_ascii_lowercase().as_str(),
            "localhost" | "unknown" | "host" | "stable-host-id" | "<stable-host-id>"
        )
}

fn percentile(sorted: &[u64], percentile: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let index = sorted
        .len()
        .saturating_mul(percentile)
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted.get(index).copied()
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn command_output(program: &str, arguments: &[&str]) -> String {
    Command::new(program)
        .args(arguments)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map_or_else(
            || "unavailable".to_owned(),
            |output| bounded_text(&output.stdout, 16 * 1024),
        )
}

fn git_output(arguments: &[&str]) -> Option<String> {
    Command::new("git")
        .arg("-C")
        .arg(workspace_root())
        .args(arguments)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_stdout_digest(arguments: &[&str]) -> Option<Digest> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root())
        .args(arguments)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| command_bytes_digest(&output.stdout))?
}

fn worktree_content_closure_metadata() -> Value {
    let root = workspace_root();
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output();
    let Ok(output) = output else {
        return Value::Null;
    };
    if !output.status.success() {
        return Value::Null;
    }
    let mut framed = Vec::new();
    let mut file_count = 0_usize;
    let mut content_bytes = 0_u64;
    let mut missing_files = 0_usize;
    for raw_path in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let Ok(path) = std::str::from_utf8(raw_path) else {
            return Value::Null;
        };
        let Ok(path_len) = u64::try_from(raw_path.len()) else {
            return Value::Null;
        };
        framed.extend_from_slice(&path_len.to_be_bytes());
        framed.extend_from_slice(raw_path);
        match fs::read(root.join(path)) {
            Ok(bytes) => {
                let Ok(byte_len) = u64::try_from(bytes.len()) else {
                    return Value::Null;
                };
                framed.push(b'F');
                framed.extend_from_slice(&byte_len.to_be_bytes());
                framed.extend_from_slice(&bytes);
                content_bytes = content_bytes.saturating_add(byte_len);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                framed.push(b'M');
                missing_files = missing_files.saturating_add(1);
            }
            Err(_) => return Value::Null,
        }
        file_count = file_count.saturating_add(1);
    }
    json!({
        "identity": Digest::sha256(
            DigestDomain::Blob,
            1,
            &[b"plakous/non-ignored-worktree-content-closure-v1", &framed],
        ).ok(),
        "file_count": file_count,
        "content_bytes": content_bytes,
        "missing_tracked_files": missing_files,
        "rule": "ordered git ls-files cached plus non-ignored untracked paths, framed with each current regular-file content or a missing marker; file modes are covered separately by commit/diff provenance",
    })
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn command_bytes_digest(bytes: impl AsRef<[u8]>) -> Option<Digest> {
    Digest::sha256(
        DigestDomain::Blob,
        1,
        &[b"plakous/perf-command-stdout-v1", bytes.as_ref()],
    )
    .ok()
}

fn bounded_text(bytes: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(limit)])
        .trim()
        .to_owned();
    if bytes.len() > limit {
        format!("{text}\n[truncated at {limit} bytes]")
    } else {
        text
    }
}

fn rustc_host(rustc_vv: &str) -> Option<&str> {
    rustc_vv
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
}

fn id<T>(index: usize, ordinal: u64) -> BenchResult<T>
where
    T: FromStr,
    T::Err: Error + 'static,
{
    Ok(format!("{index:08x}-0000-4000-8000-{ordinal:012x}").parse()?)
}

fn segment(index: usize, ordinal: u64, text: &str) -> BenchResult<HistorySegment> {
    let item = ConversationItem::new(
        id(index, ordinal)?,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new(text, None)?)],
        Provenance::UserInput,
    )?;
    Ok(HistorySegment::new(
        HistorySegmentKind::Conversation,
        vec![item],
    )?)
}

fn new_session(
    index: usize,
    durability: RuntimeDurability,
    count: u64,
    text: &str,
) -> BenchResult<NewSession> {
    let mut items = Vec::with_capacity(usize::try_from(count)?);
    for ordinal in 0..count {
        items.push(SegmentRow {
            ordinal,
            root: None,
            segment: segment(index, ordinal, text)?,
        });
    }
    Ok(NewSession {
        session: id(index, 0)?,
        branch: id(index, 1)?,
        genesis: id(index, 0)?,
        durability,
        created_at: Timestamp::new(1_700_000_000, 0)?,
        origin: LineOrigin::Created,
        binding: b"binding".to_vec(),
        context: b"context".to_vec(),
        items,
        rows: Vec::new(),
        facts: vec![FeedFact::SessionCreated {
            operation_id: format!("create-{index}"),
            seeded: count != 0,
        }],
    })
}

fn turn_commit(
    index: usize,
    at: Committed,
    ordinal: u64,
    item: HistorySegment,
) -> BenchResult<Commit> {
    let turn = id(index, ordinal)?;
    let root = RootId::Turn(turn);
    let entry = item.items()[0].id();
    Ok(Commit {
        session: at.session,
        expected: at.head,
        id: id(index, ordinal)?,
        head_kind: FeedHeadKind::Quiescent,
        next_op: 1,
        rows: vec![
            RowDelta::AdmitRoot {
                root,
                command: CommandId::new(format!("command-{ordinal}"))?,
            },
            RowDelta::AppendItems(vec![SegmentRow {
                ordinal,
                root: Some(root),
                segment: item,
            }]),
            RowDelta::CloseRoot {
                root,
                terminal: ordinal.to_be_bytes().to_vec(),
                usage: b"usage".to_vec(),
            },
        ],
        facts: vec![FeedFact::HistoryAppended {
            turn_id: Some(turn),
            segment: HistorySegmentKind::Conversation,
            first_ordinal: ordinal,
            count: 1,
            first_entry: entry,
            last_entry: entry,
            tool_results: Vec::new(),
        }],
    })
}

async fn run_trace(turns: u64, database: Option<&Database>) -> BenchResult<Committed> {
    let started = Instant::now();
    let (mut store, backend, durability) = match database {
        Some(db) => (db.open()?, "sqlite", RuntimeDurability::Required),
        None => (
            SqliteRowStore::in_memory(MemoryStoreLimits::default())?,
            "memory",
            RuntimeDurability::Disabled,
        ),
    };
    let open_ns = elapsed_ns(started);
    let request = new_session(0, durability, 1, "seed")?;
    let seed_bytes = u64::try_from(request.items[0].segment.canonical_bytes().len())?;
    let started = Instant::now();
    let mut at = store.create(request).await?;
    let create_ns = elapsed_ns(started);
    let baseline = database.map(Database::storage_bytes).transpose()?;
    let mut commit_ns = Vec::with_capacity(usize::try_from(turns)?);
    let mut appended_bytes = 0;
    for turn in 1..=turns {
        let item = segment(0, turn, "turn")?;
        let bytes = u64::try_from(item.canonical_bytes().len())?;
        let request = turn_commit(0, at, turn, item)?;
        let expected = request.id;
        let started = Instant::now();
        at = store.commit(request).await?;
        let elapsed = elapsed_ns(started);
        assert_eq!(at.head.checkpoint, expected);
        assert_eq!(at.head.revision.get(), turn);
        assert_eq!(at.seq.get(), turn + 1);
        commit_ns.push(elapsed);
        appended_bytes += bytes;
        let active = database.map(Database::storage_bytes).transpose()?;
        println!(
            "{}",
            json!({
                "schema": SCHEMA, "kind": "commit-sample", "fixture": FIXTURE,
                "backend": backend, "turns_in_trace": turns, "turn": turn,
                "elapsed_ns": elapsed, "branch_revision": at.head.revision.get(), "feed_seq": at.seq.get(),
                "appended_history_bytes": bytes, "cumulative_appended_history_bytes": appended_bytes,
                "active_db_wal_growth_bytes": active.zip(baseline).map(|(now, start)| i128::from(now) - i128::from(start)),
            })
        );
    }
    let usage = store.usage().await?;
    let [checkpoints, parts, bytes] = usage.bounds();
    assert_eq!(checkpoints.used(), turns + 1);
    assert_eq!(parts.used(), turns + 1);
    assert_eq!(bytes.used(), seed_bytes + appended_bytes);

    let mut reopen_ns = None;
    let mut storage = Value::Null;
    if let Some((db, baseline)) = database.zip(baseline) {
        let active = db.storage_bytes()?;
        store.shutdown().await?;
        drop(store);
        storage = json!({
            "post_create_db_wal_bytes": baseline,
            "active_db_wal_growth_bytes": i128::from(active) - i128::from(baseline),
            "closed_database_bytes": fs::metadata(&db.path)?.len(),
        });
        let started = Instant::now();
        store = db.open()?;
        reopen_ns = Some(elapsed_ns(started));
    }
    let started = Instant::now();
    let loaded = store.open(at.session).await?;
    let load_ns = elapsed_ns(started);
    assert_eq!(loaded.session.head, at.head);
    assert_eq!(loaded.session.branch, at.branch);
    assert_eq!(loaded.session.feed.tail(), at.seq);
    assert!(loaded.open_root.is_none());
    assert_eq!(loaded.history.len(), usize::try_from(turns + 1)?);
    for (i, item) in loaded.history.iter().enumerate() {
        assert_eq!(
            *item,
            segment(0, u64::try_from(i)?, if i == 0 { "seed" } else { "turn" })?
        );
    }
    exact_reads(&store, at, backend, turns).await?;
    assert_eq!(store.usage().await?, usage);
    store.shutdown().await?;
    commit_ns.sort_unstable();
    println!(
        "{}",
        json!({
            "schema": SCHEMA, "kind": "summary", "fixture": FIXTURE, "backend": backend,
            "turns": turns, "open_ns": open_ns, "create_ns": create_ns, "reopen_ns": reopen_ns,
            "session_open_ns": load_ns, "commit_samples": commit_ns.len(),
            "commit_median_ns": percentile(&commit_ns, 50), "commit_p95_ns": percentile(&commit_ns, 95),
            "commit_max_ns": commit_ns.last(), "retained_checkpoints": checkpoints.used(),
            "retained_history_parts": parts.used(), "retained_history_bytes": bytes.used(),
            "appended_history_bytes": appended_bytes, "storage": storage,
            "branch_revision": loaded.session.head.revision.get(), "feed_seq": loaded.session.feed.tail().get(),
        })
    );
    Ok(at)
}

async fn exact_reads(
    store: &SqliteRowStore,
    latest: Committed,
    backend: &str,
    turns: u64,
) -> BenchResult<()> {
    for turn in [turns / 2, turns] {
        // Span the next ordinal to detect a read incorrectly served from the live head.
        let request = ItemsRead {
            session: latest.session,
            at: Some(id(0, turn)?),
            first_ordinal: turn,
            count: 2,
        };
        let started = Instant::now();
        let items = store
            .items(request)
            .await?
            .ok_or("unpruned history missing")?;
        let items_ns = elapsed_ns(started);
        assert_eq!(items, [segment(0, turn, "turn")?]);

        let read = RowsRead {
            session: latest.session,
            at: id(0, turn)?,
            target: RowTarget::Terminal(RootId::Turn(id(0, turn)?)),
        };
        let started = Instant::now();
        let terminal = store.rows_at(read).await?;
        let terminal_ns = elapsed_ns(started);
        let RowsAt::Terminal(Some(terminal)) = terminal else {
            return Err("terminal missing at closing checkpoint".into());
        };
        assert_eq!(terminal.seq.get(), turn + 1);
        assert_eq!(terminal.terminal, turn.to_be_bytes());
        assert_eq!(terminal.usage, b"usage");
        let before = RowsRead {
            at: id(0, turn - 1)?,
            ..read
        };
        let started = Instant::now();
        let absent = store.rows_at(before).await?;
        let before_ns = elapsed_ns(started);
        assert_eq!(absent, RowsAt::Terminal(None));
        println!(
            "{}",
            json!({
                "schema": SCHEMA, "kind": "exact-read-sample", "fixture": FIXTURE,
                "backend": backend, "turns_in_trace": turns, "turn": turn,
                "items_ns": items_ns, "segments_returned": items.len(),
                "terminal_ns": terminal_ns, "terminal_before_close_ns": before_ns,
            })
        );
    }
    assert_eq!(store.feed_tail(latest.session).await?.tail(), latest.seq);
    Ok(())
}

fn emit_restart_probe(path: &Path, turns: u64) -> BenchResult<()> {
    let output = Command::new(std::env::current_exe()?)
        .arg("--restart-probe")
        .arg(path)
        .arg(turns.to_string())
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "restart probe failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    print!("{}", String::from_utf8(output.stdout)?);
    Ok(())
}

async fn run_sqlite_restart_probe(path: &Path, turns: u64) -> BenchResult<()> {
    let host_id = perf_host_id();
    let session = id(0, 0)?;
    let rss_before_open = linux_current_rss_bytes();
    let opened = Instant::now();
    let store = SqliteRowStore::open(path, MemoryStoreLimits::default())?;
    let open_ns = elapsed_ns(opened);
    let rss_after_open = linux_current_rss_bytes();
    let started = Instant::now();
    let loaded = store.open(session).await?;
    let load_ns = elapsed_ns(started);
    let rss_loaded = linux_current_rss_bytes();
    assert_eq!(loaded.session.head.checkpoint, id(0, turns)?);
    assert_eq!(loaded.session.head.revision.get(), turns);
    assert_eq!(loaded.session.feed.tail().get(), turns + 1);
    assert_eq!(loaded.history.len(), usize::try_from(turns + 1)?);
    assert_eq!(loaded.history.last(), Some(&segment(0, turns, "turn")?));
    println!(
        "{}",
        json!({
            "schema": SCHEMA,
            "kind": "sqlite-restart-memory-probe",
            "fixture": FIXTURE,
            "turns": turns,
            "process_isolated_from_writer": true,
            "host_id": host_id,
            "rss_source": if cfg!(target_os = "linux") { "linux-/proc/self/status-VmRSS" } else { "unavailable-on-this-target" },
            "rss_before_open_bytes": rss_before_open,
            "rss_after_open_bytes": rss_after_open,
            "rss_after_session_open_bytes": rss_loaded,
            "rss_delta_open_to_loaded_bytes": rss_after_open.zip(rss_loaded).map(|(before, after)| i128::from(after) - i128::from(before)),
            "reopen_ns": open_ns,
            "session_open_ns": load_ns,
            "history_segments": loaded.history.len(),
            "claim_scope": "raw current resident-set observations in a fresh reader process after writer shutdown; not allocator-retained bytes, peak RSS, or a portable threshold",
        })
    );
    black_box(&loaded);
    store.shutdown().await?;
    Ok(())
}

fn linux_current_rss_bytes() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()
        .map(|kibibytes| kibibytes.saturating_mul(1_024))
}

async fn run_large_store_admission() -> BenchResult<()> {
    const SESSIONS: usize = 200;
    let database = Database::new()?;
    let store = database.open()?;
    let payload = "x".repeat(64 * 1024);
    let mut target = None;
    for index in 1..=SESSIONS {
        let request = new_session(index, RuntimeDurability::Required, 1, "seed")?;
        let mut at = store.create(request).await?;
        for ordinal in 1..10 {
            let item = segment(index, ordinal, &payload)?;
            at = store.commit(turn_commit(index, at, ordinal, item)?).await?;
        }
        target = Some(at);
    }
    let at = target.ok_or("large-store target")?;
    let request = turn_commit(
        SESSIONS,
        at,
        10,
        segment(SESSIONS, 10, "fixed admission delta")?,
    )?;
    let started = Instant::now();
    let [checkpoints, parts, bytes] = store.usage().await?.bounds();
    let usage_ns = elapsed_ns(started);
    let commit_started = Instant::now();
    let accepted = store.commit(request).await?;
    let commit_ns = elapsed_ns(commit_started);
    let elapsed = elapsed_ns(started);
    assert_eq!(accepted.head.revision.get(), 10);
    assert_eq!(checkpoints.used(), u64::try_from(SESSIONS)? * 10);
    println!(
        "{}",
        json!({
            "schema": SCHEMA, "kind": "large-store-admission", "sessions": SESSIONS,
            "retained_checkpoints_before_admission": checkpoints.used(),
            "retained_history_parts_before_admission": parts.used(),
            "retained_history_bytes_before_admission": bytes.used(), "payload_bytes": payload.len(),
            "usage_ns": usage_ns, "commit_ns": commit_ns, "admission_elapsed_ns": elapsed,
            "informational": true,
        })
    );
    store.shutdown().await?;
    Ok(())
}
