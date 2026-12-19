//! Test-only crash cuts at durable WAL commits, after schema admission.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard, OnceLock};

use nix::sys::signal::{Signal, raise};
use plakous_agent::internal::rows::{CallKind, CallOutcome, CallPhase};
use rusqlite::Connection;
use rusqlite::hooks::Wal;
use rusqlite::wal::CheckpointMode;

/// A new JSONL file for one traced process.
pub const TRACE_ENV: &str = "PLAK_TEST_COMMIT_TRACE";
/// Optional `<store>:<positive ordinal>` to kill after syncing that line.
pub const KILL_ENV: &str = "PLAK_TEST_COMMIT_KILL";

struct Trace {
    file: File,
    kill: Option<(String, u64)>,
    ordinal: u64,
    stores: BTreeMap<&'static str, u64>,
}

static TRACE: OnceLock<Mutex<Trace>> = OnceLock::new();

thread_local! {
    static LABEL: Cell<&'static str> = const { Cell::new("unlabelled") };
    static TABLES: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    static CLASSES: RefCell<BTreeSet<&'static str>> = const { RefCell::new(BTreeSet::new()) };
    // SQLite calls the commit and WAL hooks on the same thread. Serialize
    // the interval between them so a cut at K cannot also persist K+1.
    static PENDING: Cell<Option<(&'static str, MutexGuard<'static, Trace>)>> = const { Cell::new(None) };
}

/// Restores the previous method label when the synchronous operation ends.
#[must_use]
pub struct LabelGuard(&'static str, PhantomData<Rc<()>>);

impl Drop for LabelGuard {
    fn drop(&mut self) {
        LABEL.set(self.0);
        settle();
    }
}

/// Labels this thread's commits for the lifetime of the guard.
pub fn label(name: &'static str) -> LabelGuard {
    LabelGuard(LABEL.replace(name), PhantomData)
}

/// Discard rolled-back or frameless transactions, which have no WAL callback.
pub(in crate::sessions::store) fn settle() {
    PENDING.take();
    TABLES.with_borrow_mut(BTreeSet::clear);
    CLASSES.with_borrow_mut(BTreeSet::clear);
}

/// SQLite's update hook skips `WITHOUT ROWID` tables. The row engine uses
/// just three statement prefixes; observe their targets, never their binds.
pub(super) fn changed(statement: &str) {
    if TRACE.get().is_none() {
        return;
    }
    let table = ["INSERT INTO ", "UPDATE ", "DELETE FROM "]
        .into_iter()
        .find_map(|prefix| statement.strip_prefix(prefix))
        .and_then(|rest| rest.split_ascii_whitespace().next())
        .unwrap_or_else(|| diverged("unknown row statement"));
    TABLES.with_borrow_mut(|tables| tables.insert(table.to_owned()));
}

pub(super) fn call(kind: CallKind, phase: CallPhase) {
    if kind != CallKind::Effect || TRACE.get().is_none() {
        return;
    }
    let class = match phase {
        CallPhase::Prepared(_) => "change:effect:prepared",
        CallPhase::DecisionRequired => "change:effect:decision_required",
        CallPhase::Claimed => "change:effect:claimed",
        CallPhase::Dispatched => "change:effect:dispatched",
        CallPhase::Settled(CallOutcome::Completed) => "change:effect:completed",
        CallPhase::Settled(CallOutcome::Failed) => "change:effect:failed",
        CallPhase::Settled(CallOutcome::NotRun) => "change:effect:not_run",
        CallPhase::Unresolved => "change:effect:outcome_unknown",
        CallPhase::Folded => "change:effect:folded",
        CallPhase::Retired => "change:effect:retired",
    };
    CLASSES.with_borrow_mut(|classes| classes.insert(class));
}

fn diverged(reason: &str) -> ! {
    eprintln!("DIVERGENT commit-trace: {reason}");
    std::process::exit(86);
}

fn target() -> Option<(String, u64)> {
    let value = std::env::var_os(KILL_ENV)?;
    let Some((store @ ("runtime" | "product" | "tree"), number)) =
        value.to_str().and_then(|value| value.split_once(':'))
    else {
        diverged("invalid kill target");
    };
    let ordinal = number
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or_else(|| diverged("invalid kill ordinal"));
    Some((store.to_owned(), ordinal))
}

/// Installs tracing on a WAL connection. Without `TRACE_ENV` this is inert.
///
/// # Errors
/// Returns a hook registration failure. Trace I/O failure exits with code 86.
pub fn install(connection: &mut Connection, store: &'static str) -> rusqlite::Result<bool> {
    let Some(path) = std::env::var_os(TRACE_ENV) else {
        return Ok(false);
    };
    let trace = TRACE.get_or_init(|| {
        Mutex::new(Trace {
            file: OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)
                .unwrap_or_else(|_| diverged("expected a new writable trace file")),
            kill: target(),
            ordinal: 0,
            stores: BTreeMap::new(),
        })
    });
    connection.update_hook(Some(|_, database: &str, table: &str, _| {
        if database == "main" {
            TABLES.with_borrow_mut(|tables| tables.insert(table.to_owned()));
        }
    }))?;
    connection.commit_hook(Some(move || {
        PENDING.take();
        let guard = trace.lock().unwrap_or_else(|_| diverged("poisoned trace"));
        PENDING.set(Some((store, guard)));
        false
    }))?;
    connection.rollback_hook(Some(settle))?;
    connection.wal_hook(Some(|wal: &mut Wal, pages| {
        let (store, mut trace) = PENDING.take().unwrap_or_else(|| diverged("missing commit"));
        trace.committed(store);
        drop(trace);
        if pages >= 1000 {
            let _ = wal.checkpoint_v2(CheckpointMode::PASSIVE);
        }
        Ok(())
    }))?;
    Ok(true)
}

impl Trace {
    fn committed(&mut self, store: &'static str) {
        self.ordinal += 1;
        let count = self.stores.entry(store).or_default();
        *count += 1;
        let line = serde_json::json!({
            "ordinal": self.ordinal, "store": store, "store_index": *count,
            "store_ordinal": *count, "label": LABEL.get(), "tables": TABLES.take(),
            "indexed": true, "classes": CLASSES.take(), "retired": 0,
        });
        if writeln!(self.file, "{line}")
            .and_then(|()| self.file.sync_all())
            .is_err()
        {
            diverged("could not sync trace line");
        }
        if self
            .kill
            .as_ref()
            .is_some_and(|(name, n)| name == store && n == count)
        {
            let _ = raise(Signal::SIGKILL);
            diverged("SIGKILL returned");
        }
    }
}
