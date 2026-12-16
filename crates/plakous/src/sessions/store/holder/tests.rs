use std::fs::File;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{FORMAT, HolderClaims, host};
use plakous_agent::internal::{BranchLease, LeaseDomain, LeaseInstant, RunId, SessionRef};
use plakous_model::{BranchId, SessionId};

fn session() -> SessionRef {
    branch(0)
}

fn branch(n: u128) -> SessionRef {
    SessionRef::new(
        SessionId::try_from(uuid::Uuid::from_u128(0x5e55_1041)).expect("session"),
        BranchId::try_from(uuid::Uuid::from_u128(0xb4a4_c401 + n)).expect("branch"),
    )
}

fn fence(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("fence")
}

fn owner(n: u128) -> RunId {
    RunId::try_from(uuid::Uuid::from_u128(0x0e4e_0000 + n)).expect("owner")
}

/// The active grant of `session` under `fence` to `owner`.
fn lease(session: SessionRef, fence: u64, owner: RunId) -> BranchLease {
    BranchLease::from_store(
        session,
        owner,
        self::fence(fence),
        LeaseInstant::new(LeaseDomain::new([1; 16], [2; 32]), 100, 0).expect("expiry"),
        self::fence(30),
    )
}

fn holders(directory: &Path) -> PathBuf {
    directory.join("runtime.sqlite3-holders")
}

fn stem(session: SessionRef) -> String {
    format!("{}.{}", session.session_id(), session.branch_id())
}

fn record_path(directory: &Path, session: SessionRef) -> PathBuf {
    holders(directory).join(format!("{}.holder", stem(session)))
}

fn lock_path(directory: &Path, identity: &str) -> PathBuf {
    holders(directory).join(format!("{identity}.lock"))
}

/// The record a process on this host writes.
fn local_record(identity: &str, fence: u64, owner: RunId) -> String {
    format!(
        "{FORMAT} {} {identity}\nfence {fence}\nowner {owner}\n",
        host()
    )
}

fn private_holders(directory: &Path) {
    std::fs::create_dir_all(holders(directory)).expect("holder directory");
    std::fs::set_permissions(holders(directory), std::fs::Permissions::from_mode(0o700))
        .expect("private holder directory");
}

/// Plants another process's claim: its lock file, and its record for
/// `session` under `fence` to `owner`. The lock is free unless the caller
/// locks it.
fn plant(directory: &Path, identity: &str, session: SessionRef, fence: u64, owner: RunId) -> File {
    private_holders(directory);
    std::fs::write(
        record_path(directory, session),
        local_record(identity, fence, owner),
    )
    .expect("record");
    File::create(lock_path(directory, identity)).expect("lock file")
}

fn lock(file: &File) {
    rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("test lock");
}

fn names(directory: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(holders(directory))
        .expect("holder directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("name")
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// Only proof counts. A store written before records existed has none, a
/// holder on another machine has one this host cannot speak for, a branch
/// this very process holds is obviously not free, a record of another grant
/// says nothing about the current one, and a live holder keeps its lock.
/// None of those is a dead holder, and each keeps the lease's clock.
#[test]
fn nothing_short_of_a_free_lock_named_by_the_active_grant_proves_a_holder_died() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let database = directory.path().join("runtime.sqlite3");
    let claims = HolderClaims::beside(&database);
    let active = lease(session(), 2, owner(1));

    // A store from before records existed: no file at all.
    assert!(
        !claims.holder_is_gone(&lease(session(), 1, owner(1))),
        "an absent record is an unknown holder, not a dead one"
    );

    // A holder this store is itself holding, and another store of this same
    // process reading the record that names this process.
    let mut holding = HolderClaims::beside(&database);
    holding.claim(session(), fence(1), owner(1)).expect("claim");
    assert!(holding.holds(session()));
    assert!(
        !holding.holder_is_gone(&lease(session(), 1, owner(1))),
        "a branch this store holds is not free"
    );
    assert!(
        !claims.holder_is_gone(&lease(session(), 1, owner(1))),
        "this process is not proven dead by a lock it holds itself"
    );
    holding.release(session());

    // A dead process on this host whose record names the active grant.
    let dead = "999999-00000000000000aa";
    let lock_file = plant(directory.path(), dead, session(), 2, owner(1));
    assert!(
        claims.holder_is_gone(&active),
        "a free lock named by this host, another process and the active grant is proof"
    );

    // A stale record: the holder it names held an earlier grant.
    assert!(
        !claims.holder_is_gone(&lease(session(), 3, owner(1))),
        "a record naming an earlier fence says nothing about the active grant"
    );

    // The same fence granted to another owner: the record's grant never
    // committed, and the live grant reused its fence.
    assert!(
        !claims.holder_is_gone(&lease(session(), 2, owner(2))),
        "a record naming another owner under the active fence is not proof"
    );

    // The same record while its process still holds its lock.
    lock(&lock_file);
    assert!(
        !claims.holder_is_gone(&active),
        "a held lock is a live holder"
    );
    drop(lock_file);
    assert!(claims.holder_is_gone(&active));

    // A record whose lock file is gone proves nothing.
    std::fs::remove_file(lock_path(directory.path(), dead)).expect("remove lock");
    assert!(
        !claims.holder_is_gone(&active),
        "a record without its lock file is not proof"
    );
    drop(plant(directory.path(), dead, session(), 2, owner(1)));

    // A holder on another machine, whose lock this host can take and must
    // not read anything into.
    std::fs::write(
        record_path(directory.path(), session()),
        format!(
            "{FORMAT} some-other-host {dead}\nfence 2\nowner {}\n",
            owner(1)
        ),
    )
    .expect("foreign record");
    assert!(
        !claims.holder_is_gone(&active),
        "a holder on another host is not proven dead by a lock this host can take"
    );

    // A record this build cannot read names no grant at all.
    let host = host();
    let owner = owner(1);
    for unreadable in [
        String::new(),
        format!("plak-holder-v2 {host} {dead}\nfence 2\n"),
        format!("{FORMAT} {host} {dead}\nfence 2\n"),
        format!("{FORMAT} {host} {dead}\nfence x\nowner {owner}\n"),
        format!("{FORMAT} {host} {dead}\nfence 2\nowner \n"),
        format!("{FORMAT} {host} {dead}\nfence 2\nowner {owner}\nmore\n"),
        format!("{FORMAT} {host} 999999-00000000000000AA\nfence 2\nowner {owner}\n"),
        format!("{FORMAT} {host} {dead}"),
        format!("{}\n", "x".repeat(4096)),
    ] {
        std::fs::write(record_path(directory.path(), session()), &unreadable)
            .expect("unreadable record");
        assert!(
            !claims.holder_is_gone(&active),
            "an unreadable record {unreadable:?} is not proof"
        );
    }
}

/// A record cannot point the probe outside the directory: a free lock at
/// the traversal target of `../<identity>` is not proof.
#[test]
fn a_record_cannot_point_its_probe_outside_the_directory() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let database = directory.path().join("runtime.sqlite3");
    let dead = "999999-00000000000000ab";
    private_holders(directory.path());
    drop(File::create(directory.path().join(format!("{dead}.lock"))).expect("outside lock"));
    std::fs::write(
        record_path(directory.path(), session()),
        local_record(&format!("../{dead}"), 2, owner(1)),
    )
    .expect("traversing record");
    assert!(
        !HolderClaims::beside(&database).holder_is_gone(&lease(session(), 2, owner(1))),
        "a record naming a path outside the directory is not proof"
    );
}

/// A dead claimant's record can never prove a later grant's holder gone.
///
/// A grant that never committed leaves its fence unconsumed, so a holder that
/// died inside one leaves a record naming the fence the next grant receives.
/// When the next claimant cannot replace or remove it — here its directory
/// is not writable — the record still names the dead claimant's own owner,
/// not the live grant's.
#[test]
fn a_dead_claimants_record_never_matches_a_later_grant_of_its_fence() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let database = directory.path().join("runtime.sqlite3");
    let dead = "999999-00000000000000bb";
    drop(plant(directory.path(), dead, session(), 4, owner(1)));
    std::fs::set_permissions(
        holders(directory.path()),
        std::fs::Permissions::from_mode(0o500),
    )
    .expect("read-only holder directory");

    let mut live = HolderClaims::beside(&database);
    live.claim(session(), fence(4), owner(2)).expect("claim");
    let checker = HolderClaims::beside(&database);
    let refused = !checker.holder_is_gone(&lease(session(), 4, owner(2)));
    std::fs::set_permissions(
        holders(directory.path()),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("writable holder directory");
    assert!(
        refused,
        "the dead claimant's record does not name the live grant's owner"
    );
}

/// A directory another user could write is no place for proof: claims there
/// are unavailable, and records there are not read.
#[test]
fn a_holder_directory_others_can_write_holds_no_proof() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let database = directory.path().join("runtime.sqlite3");
    let dead = "999999-00000000000000bd";
    drop(plant(directory.path(), dead, session(), 1, owner(1)));
    std::fs::set_permissions(
        holders(directory.path()),
        std::fs::Permissions::from_mode(0o770),
    )
    .expect("group-writable holder directory");
    let mut claims = HolderClaims::beside(&database);
    assert!(!claims.holder_is_gone(&lease(session(), 1, owner(1))));
    claims.claim(branch(1), fence(1), owner(1)).expect("claim");
    assert!(!claims.holds(branch(1)));
    assert!(!record_path(directory.path(), branch(1)).exists());
}

const CHILD_DATABASE: &str = "PLAKOUS_STORE_HOLDER_CHILD_DATABASE";
const CHILD_FIRST_BRANCH: &str = "PLAKOUS_STORE_HOLDER_CHILD_FIRST_BRANCH";
const CONCURRENT: &str = "sessions::store::holder::tests::two_processes_claim_concurrently_and_each_proves_only_its_own_death";
const BRANCHES_PER_CHILD: u128 = 64;
const SHARED_BRANCH: u128 = 1_000;
const SHARED_ROUNDS: u64 = 200;

/// Kills its child when dropped, so a failed assertion leaves no orphan.
struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Child {
    fn spawn(database: &Path, first_branch: u128) -> Self {
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", CONCURRENT, "--nocapture"])
            .env(CHILD_DATABASE, database)
            .env(CHILD_FIRST_BRANCH, first_branch.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("child");
        Self(child)
    }

    fn wait_for_claims(&mut self) {
        use std::io::Read as _;
        let mut out = self.0.stdout.take().expect("child stdout");
        let mut seen = String::new();
        let mut byte = [0_u8; 1];
        while !seen.contains("held") {
            assert_ne!(
                out.read(&mut byte).expect("child output"),
                0,
                "child exited"
            );
            seen.push(char::from(byte[0]));
        }
    }

    fn kill(mut self) {
        self.0.kill().expect("kill child");
        self.0.wait().expect("reap child");
    }
}

/// The owner a child's grants are recorded under.
fn child_owner(first_branch: u128) -> RunId {
    owner(0x100 + first_branch)
}

/// The child half: claims its own branches, then races the other child on a
/// shared branch with fences of its own parity, then holds everything.
fn concurrent_child(database: &Path, first_branch: u128) {
    let mut claims = HolderClaims::beside(database);
    for n in first_branch..first_branch + BRANCHES_PER_CHILD {
        claims
            .claim(branch(n), fence(1), child_owner(first_branch))
            .expect("claim");
        assert!(claims.holds(branch(n)), "child claim {n}");
    }
    claims.sweep_if_pending();
    let parity = u64::from(first_branch != 0);
    for round in 0..SHARED_ROUNDS {
        claims
            .claim(
                branch(SHARED_BRANCH),
                fence(2 * round + 1 + parity),
                child_owner(first_branch),
            )
            .expect("claim");
    }
    println!("held");
    std::thread::sleep(Duration::from_secs(600));
}

/// Two processes claim branches in one directory at once, each under its own
/// lock, and each one's death proves only its own branches gone.
///
/// Both also replace the record of one shared branch hundreds of times while
/// this process reads it: every record read is a whole one, never a torn
/// write that could name the wrong grant.
#[test]
fn two_processes_claim_concurrently_and_each_proves_only_its_own_death() {
    if let Some(database) = std::env::var_os(CHILD_DATABASE) {
        let first = std::env::var(CHILD_FIRST_BRANCH)
            .expect("first branch")
            .parse()
            .expect("first branch number");
        concurrent_child(Path::new(&database), first);
        return;
    }
    let directory = tempfile::tempdir().expect("temporary directory");
    let database = directory.path().join("runtime.sqlite3");
    let mut children = [Child::spawn(&database, 0), Child::spawn(&database, 100)];

    let shared = record_path(directory.path(), branch(SHARED_BRANCH));
    // A liveness bound only: generous, so load never trips it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut reads = 0_usize;
    while Instant::now() < deadline && reads < 2_000 {
        if let Ok(recorded) = std::fs::read_to_string(&shared) {
            assert!(
                super::parse_record(&recorded).is_some(),
                "a whole record, never a torn one: {recorded:?}"
            );
            reads += 1;
        }
    }
    for child in &mut children {
        child.wait_for_claims();
    }
    let [first, second] = children;

    let first_grants = || (0..BRANCHES_PER_CHILD).map(|n| lease(branch(n), 1, child_owner(0)));
    let second_grants =
        || (100..100 + BRANCHES_PER_CHILD).map(|n| lease(branch(n), 1, child_owner(100)));
    let locks = names(directory.path())
        .into_iter()
        .filter(|name| name.strip_suffix(".lock").is_some())
        .count();
    assert_eq!(locks, 2, "one lock per process");
    let holder = |session| {
        super::read_record(&record_path(directory.path(), session))
            .expect("record")
            .identity
    };
    let (first_holder, second_holder) = (holder(branch(0)), holder(branch(100)));
    assert_ne!(first_holder, second_holder);
    assert!(first_grants().all(|grant| holder(grant.session()) == first_holder));
    assert!(second_grants().all(|grant| holder(grant.session()) == second_holder));

    let claims = HolderClaims::beside(&database);
    assert!(
        first_grants()
            .chain(second_grants())
            .all(|grant| !claims.holder_is_gone(&grant)),
        "live holders are not gone"
    );
    first.kill();
    assert!(
        first_grants().all(|grant| claims.holder_is_gone(&grant)),
        "the dead process's branches are proven gone"
    );
    assert!(
        second_grants().all(|grant| !claims.holder_is_gone(&grant)),
        "the live process's branches are not"
    );
    second.kill();
    assert!(second_grants().all(|grant| claims.holder_is_gone(&grant)));
}
