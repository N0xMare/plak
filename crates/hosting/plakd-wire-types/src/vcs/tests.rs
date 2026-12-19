//! Identity goldens for the runner VCS protocol: the exact bytes of one
//! value of every call and DTO. A runner and a hosted tree built from
//! different revisions still speak one runner protocol only while these bytes
//! hold, so a changed line here is a wire change, never a refactor.

use std::path::Path;

use super::*;

/// identity golden: a change here is a runner wire change and needs the
/// maintainers' decision. Pinned from the runner's own definitions before
/// they moved here.
const VCS_PINS: &[(&str, &str)] = &[
    ("call/path_exists", r#"{"op":"path_exists","path":"/w"}"#),
    (
        "call/jj_copy_dirs",
        r#"{"op":"jj_copy_dirs","launch":"/w"}"#,
    ),
    ("call/label", r#"{"op":"label","path":"/w"}"#),
    ("call/dirty", r#"{"op":"dirty","path":"/w"}"#),
    (
        "call/ahead_behind",
        r#"{"op":"ahead_behind","child":"/w/.plak/worktrees/a2","parent":"/w","base":"b1"}"#,
    ),
    (
        "call/diverged_from_base",
        r#"{"op":"diverged_from_base","path":"/w","base_change_id":null,"base_commit":"b1"}"#,
    ),
    (
        "call/copy_is_over_candidate",
        r#"{"op":"copy_is_over_candidate","launch":"/w","copy_id":"a2","candidate":{"history_left_base":false,"commit":"c2","content":"t2","change_id":"z2"}}"#,
    ),
    (
        "call/history_left_base",
        r#"{"op":"history_left_base","path":"/w","base":"b1","sealed":"s1"}"#,
    ),
    (
        "call/check_reclaimable",
        r#"{"op":"check_reclaimable","path":"/w/.plak/worktrees/a2","sealed":{"history_left_base":false,"commit":"c1","content":"t1","change_id":null}}"#,
    ),
    (
        "call/prepare_refresh",
        r#"{"op":"prepare_refresh","request":{"parent":"/w","child":"/w/.plak/worktrees/a2","base":"b1","branch":"plak/t1/a2","namespace":"ns","agent":"a2"}}"#,
    ),
    (
        "call/prepare_refresh_conflicts",
        r#"{"op":"prepare_refresh","request":{"parent":"/w","child":"/w/.plak/worktrees/a2","base":"b1","branch":"plak/t1/a2","namespace":"ns","agent":"a2","conflicts":true}}"#,
    ),
    (
        "call/mint",
        r#"{"op":"mint","request":{"launch":"/w","agent_id":"a2","namespace":"ns","parent_cwd":"/w/sub","mode":"fork","base":{"history_left_base":false,"commit":"c2","content":"t2","change_id":"z2"}}}"#,
    ),
    (
        "call/seal",
        r#"{"op":"seal","child_path":"/w/.plak/worktrees/a2","namespace":"ns","candidate_id":"cand-a2-1","base_commit":"b1"}"#,
    ),
    (
        "call/unpin",
        r#"{"op":"unpin","child_path":"/w/.plak/worktrees/a2","namespace":"ns","candidate_id":"cand-a2-1"}"#,
    ),
    (
        "call/restore_copy_base",
        r#"{"op":"restore_copy_base","path":"/w/.plak/worktrees/a2","namespace":"ns","agent":"a2","base":"b1"}"#,
    ),
    (
        "call/adopt",
        r#"{"op":"adopt","request":{"resolver_paths":[],"target_path":"/w","child_path":"/w/.plak/worktrees/a2","base_commit":"b1","base_change_id":"z1","candidate":{"history_left_base":true,"commit":"c3","content":"t3","change_id":"z3"},"expected_target":"c0:t0","namespace":"ns","candidate_id":"cand-a2-1","source_agent_id":"a2"}}"#,
    ),
    (
        "call/mint_hook",
        r#"{"op":"mint_hook","cwd":"/w/.plak/worktrees/a2","command":"make setup","env":{"PLAK_AGENT":"a2"}}"#,
    ),
    (
        "call/unmint",
        r#"{"op":"unmint","launch":"/w","path":"/w/.plak/worktrees/a2","namespace":"ns"}"#,
    ),
    (
        "call/apply_refresh",
        r#"{"op":"apply_refresh","plan":{"request":{"parent":"/w","child":"/w/.plak/worktrees/a2","base":"b1","branch":"plak/t1/a2","namespace":"ns","agent":"a2"},"parent":"p1","parent_content":"pt1","child":"k1","child_content":"kt1","merged_content":"mt1","head_old":"h0","merge_commit":"m1"},"recover":true}"#,
    ),
    (
        "call/trim_disposable_target",
        r#"{"op":"trim_disposable_target","path":"/w/.plak/worktrees/a2"}"#,
    ),
    (
        "call/transfer_root",
        r#"{"op":"transfer_root","runner_id":"r1","tree_id":"t1"}"#,
    ),
    (
        "call/sweep_transfers",
        r#"{"op":"sweep_transfers","repo":"/w","max_age_secs":3600}"#,
    ),
    (
        "call/snapshot_base",
        r#"{"op":"snapshot_base","parent_cwd":"/w","namespace":"ns","agent":"a2"}"#,
    ),
    (
        "call/bundle_create",
        r#"{"op":"bundle_create","repo":"/w","reference":"refs/plak/ns/transfers/a2","exclude":["c0"]}"#,
    ),
    (
        "call/bundle_read",
        r#"{"op":"bundle_read","repo":"/w","id":"b-1","offset":0,"len":1048576}"#,
    ),
    (
        "call/bundle_drop",
        r#"{"op":"bundle_drop","repo":"/w","id":"b-1"}"#,
    ),
    (
        "call/bundle_write",
        r#"{"op":"bundle_write","repo":"/m","id":"b-1","offset":4,"bytes":"00ff"}"#,
    ),
    (
        "call/bundle_apply",
        r#"{"op":"bundle_apply","repo":"/m","id":"b-1","digest":"d1","namespace":"ns","fetch":[["refs/a","refs/b"]],"pins":[["refs/c","c1"]]}"#,
    ),
    (
        "call/ref_commit",
        r#"{"op":"ref_commit","repo":"/m","reference":"refs/b"}"#,
    ),
    (
        "snapshot/git",
        r#"{"history_left_base":false,"commit":"c1","content":"t1","change_id":null}"#,
    ),
    (
        "snapshot/jj",
        r#"{"history_left_base":true,"commit":"c3","content":"t3","change_id":"z3"}"#,
    ),
    (
        "minted_copy/fork",
        r#"{"path":"/w/.plak/worktrees/a2","branch":"plak/t1/a2","base":{"history_left_base":false,"commit":"c1","content":"t1","change_id":null}}"#,
    ),
    (
        "minted_copy/snapshot",
        r#"{"path":"/w/.plak/workspaces/a3","branch":null,"base":{"history_left_base":false,"commit":"c2","content":"t2","change_id":"z2"}}"#,
    ),
    (
        "owned_mint",
        r#"{"launch":"/w","agent_id":"a2","namespace":"ns","parent_cwd":"/w/sub","mode":"fork","base":{"history_left_base":false,"commit":"c2","content":"t2","change_id":"z2"}}"#,
    ),
    (
        "owned_adopt",
        r#"{"resolver_paths":[],"target_path":"/w","child_path":"/w/.plak/worktrees/a2","base_commit":"b1","base_change_id":"z1","candidate":{"history_left_base":true,"commit":"c3","content":"t3","change_id":"z3"},"expected_target":"c0:t0","namespace":"ns","candidate_id":"cand-a2-1","source_agent_id":"a2"}"#,
    ),
    (
        "owned_adopt/resolver_paths",
        r#"{"resolver_paths":["src/lib.rs"],"target_path":"/w","child_path":"/w/.plak/worktrees/a2","base_commit":"b1","base_change_id":"z1","candidate":{"history_left_base":true,"commit":"c3","content":"t3","change_id":"z3"},"expected_target":"c0:t0","namespace":"ns","candidate_id":"cand-a2-1","source_agent_id":"a2"}"#,
    ),
    (
        "adopt_landing",
        r#"{"target_before":"c0:t0","target_after":"c1:t1","files_changed":3,"files":[{"status":"Added","path":"a.rs","from":null},{"status":"Renamed","path":"b.rs","from":"old.rs"},{"status":"TypeChanged","path":"c","from":null}],"child_base":{"history_left_base":false,"commit":"c1","content":"t1","change_id":null}}"#,
    ),
    (
        "adopt_failure/not_applicable",
        r#"{"NotApplicable":"revert"}"#,
    ),
    (
        "adopt_failure/recovery_required",
        r#"{"RecoveryRequired":"publish"}"#,
    ),
    (
        "adopt_failure/conflict",
        r#"{"Conflict":{"paths":[{"path":"src/lib.rs","kind":"contents"}]}}"#,
    ),
    (
        "adopt_failure/target_changed",
        r#"{"TargetChanged":"c2:t2"}"#,
    ),
    ("adopt_failure/unavailable", r#"{"Unavailable":"no git"}"#),
    (
        "answer/adopt_landed",
        r#"{"Ok":{"Ok":{"target_before":"c0:t0","target_after":"c1:t1","files_changed":3,"files":[{"status":"Added","path":"a.rs","from":null},{"status":"Renamed","path":"b.rs","from":"old.rs"},{"status":"TypeChanged","path":"c","from":null}],"child_base":{"history_left_base":false,"commit":"c1","content":"t1","change_id":null}}}}"#,
    ),
    (
        "answer/adopt_failed",
        r#"{"Ok":{"Err":{"Conflict":{"paths":[{"path":"src/lib.rs","kind":"contents"}]}}}}"#,
    ),
    (
        "answer/err",
        r#"{"Err":{"kind":"MintUnavailable","detail":"the runner does not serve this workspace","reclamation_refusal":null}}"#,
    ),
    (
        "vcs_error/mint_failed",
        r#"{"kind":"MintFailed","detail":"x","reclamation_refusal":null}"#,
    ),
    (
        "vcs_error/seal_failed",
        r#"{"kind":"SealFailed","detail":"x","reclamation_refusal":null}"#,
    ),
    (
        "vcs_error/hook_failed",
        r#"{"kind":"HookFailed","detail":"x","reclamation_refusal":null}"#,
    ),
    (
        "vcs_error/recovery_required",
        r#"{"kind":"RecoveryRequired","detail":"x","reclamation_refusal":null}"#,
    ),
    (
        "vcs_error/static_coverage",
        r#"{"kind":"MintUnavailable","detail":"x","reclamation_refusal":"StaticCoverage"}"#,
    ),
    (
        "vcs_error/changed_after_seal",
        r#"{"kind":"MintUnavailable","detail":"x","reclamation_refusal":"ChangedAfterSeal"}"#,
    ),
    ("refresh_preparation/unchanged", r#""Unchanged""#),
    ("refresh_preparation/skipped", r#"{"Skipped":"busy"}"#),
    (
        "refresh_preparation/conflict",
        r#"{"Conflict":[{"path":"a","kind":"binary"}]}"#,
    ),
    (
        "refresh_preparation/ready",
        r#"{"Ready":{"request":{"parent":"/w","child":"/w/.plak/worktrees/a2","base":"b1","branch":"plak/t1/a2","namespace":"ns","agent":"a2"},"parent":"p1","parent_content":"pt1","child":"k1","child_content":"kt1","merged_content":"mt1","head_old":"h0","merge_commit":"m1"}}"#,
    ),
    (
        "refresh_preparation/ready_conflicts",
        r#"{"Ready":{"request":{"parent":"/w","child":"/w/.plak/worktrees/a2","base":"b1","branch":"plak/t1/a2","namespace":"ns","agent":"a2","conflicts":true},"parent":"p1","parent_content":"pt1","child":"k1","child_content":"kt1","merged_content":"mt1","head_old":"h0","merge_commit":"m1","conflicts":[{"path":"a","kind":"contents"}]}}"#,
    ),
    ("refresh_applied/refreshed", r#""Refreshed""#),
    ("refresh_applied/abandoned", r#"{"Abandoned":"moved"}"#),
    ("bundle_facts", r#"{"id":"b-1","digest":"d1","len":42}"#),
];

fn snapshot(n: u8) -> VcsSnapshot {
    VcsSnapshot {
        history_left_base: n == 3,
        commit: format!("c{n}"),
        content: format!("t{n}"),
        change_id: (n > 1).then(|| format!("z{n}")),
    }
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap()
}

fn refresh_request() -> RefreshRequest {
    RefreshRequest {
        parent: "/w".into(),
        child: "/w/.plak/worktrees/a2".into(),
        base: "b1".to_owned(),
        branch: "plak/t1/a2".to_owned(),
        namespace: "ns".to_owned(),
        agent: "a2".to_owned(),
        conflicts: false,
    }
}

fn refresh_plan() -> RefreshPlan {
    RefreshPlan {
        request: refresh_request(),
        parent: "p1".to_owned(),
        parent_content: "pt1".to_owned(),
        child: "k1".to_owned(),
        child_content: "kt1".to_owned(),
        merged_content: "mt1".to_owned(),
        head_old: "h0".to_owned(),
        merge_commit: "m1".to_owned(),
        conflicts: Vec::new(),
    }
}

fn conflict() -> AdoptFailure {
    AdoptFailure::Conflict {
        paths: vec![ConflictPath {
            path: "src/lib.rs".to_owned(),
            kind: "contents".to_owned(),
        }],
    }
}

fn mint() -> OwnedMint {
    let base = snapshot(2);
    OwnedMint::of(&MintRequest {
        launch: Path::new("/w"),
        agent_id: "a2",
        namespace: "ns",
        parent_cwd: Path::new("/w/sub"),
        mode: WorkspaceMode::Fork,
        base: Some(&base),
    })
}

fn adopt(resolver_paths: &[String]) -> OwnedAdopt {
    let candidate = snapshot(3);
    OwnedAdopt::of(&AdoptRequest {
        target_path: Path::new("/w"),
        child_path: Path::new("/w/.plak/worktrees/a2"),
        base_commit: "b1",
        base_change_id: Some("z1"),
        candidate: &candidate,
        expected_target: Some("c0:t0"),
        namespace: "ns",
        resolver_paths,
        candidate_id: "cand-a2-1",
        source_agent_id: Some("a2"),
    })
}

/// One value of every DTO and every call, by name, as JSON.
fn samples() -> Vec<(&'static str, String)> {
    let path = |text: &str| PathBuf::from(text);
    let calls: Vec<(&'static str, VcsCall)> = vec![
        ("call/path_exists", VcsCall::PathExists { path: path("/w") }),
        (
            "call/jj_copy_dirs",
            VcsCall::JjCopyDirs { launch: path("/w") },
        ),
        ("call/label", VcsCall::Label { path: path("/w") }),
        ("call/dirty", VcsCall::Dirty { path: path("/w") }),
        (
            "call/ahead_behind",
            VcsCall::AheadBehind {
                child: path("/w/.plak/worktrees/a2"),
                parent: path("/w"),
                base: Some("b1".to_owned()),
            },
        ),
        (
            "call/diverged_from_base",
            VcsCall::DivergedFromBase {
                path: path("/w"),
                base_change_id: None,
                base_commit: "b1".to_owned(),
            },
        ),
        (
            "call/copy_is_over_candidate",
            VcsCall::CopyIsOverCandidate {
                launch: path("/w"),
                copy_id: "a2".to_owned(),
                candidate: snapshot(2),
            },
        ),
        (
            "call/history_left_base",
            VcsCall::HistoryLeftBase {
                path: path("/w"),
                base: "b1".to_owned(),
                sealed: "s1".to_owned(),
            },
        ),
        (
            "call/check_reclaimable",
            VcsCall::CheckReclaimable {
                path: path("/w/.plak/worktrees/a2"),
                sealed: Some(snapshot(1)),
            },
        ),
        (
            "call/prepare_refresh",
            VcsCall::PrepareRefresh {
                request: refresh_request(),
            },
        ),
        (
            "call/prepare_refresh_conflicts",
            VcsCall::PrepareRefresh {
                request: RefreshRequest {
                    conflicts: true,
                    ..refresh_request()
                },
            },
        ),
        ("call/mint", VcsCall::Mint { request: mint() }),
        (
            "call/seal",
            VcsCall::Seal {
                child_path: path("/w/.plak/worktrees/a2"),
                namespace: "ns".to_owned(),
                candidate_id: "cand-a2-1".to_owned(),
                base_commit: "b1".to_owned(),
            },
        ),
        (
            "call/unpin",
            VcsCall::Unpin {
                child_path: path("/w/.plak/worktrees/a2"),
                namespace: "ns".to_owned(),
                candidate_id: "cand-a2-1".to_owned(),
            },
        ),
        (
            "call/restore_copy_base",
            VcsCall::RestoreCopyBase {
                path: path("/w/.plak/worktrees/a2"),
                namespace: "ns".to_owned(),
                agent: "a2".to_owned(),
                base: "b1".to_owned(),
            },
        ),
        (
            "call/adopt",
            VcsCall::Adopt {
                request: Box::new(adopt(&[])),
            },
        ),
        (
            "call/mint_hook",
            VcsCall::MintHook {
                cwd: path("/w/.plak/worktrees/a2"),
                command: "make setup".to_owned(),
                env: [("PLAK_AGENT".to_owned(), "a2".to_owned())].into(),
            },
        ),
        (
            "call/unmint",
            VcsCall::Unmint {
                launch: path("/w"),
                path: path("/w/.plak/worktrees/a2"),
                namespace: "ns".to_owned(),
            },
        ),
        (
            "call/apply_refresh",
            VcsCall::ApplyRefresh {
                plan: refresh_plan(),
                recover: true,
            },
        ),
        (
            "call/trim_disposable_target",
            VcsCall::TrimDisposableTarget {
                path: path("/w/.plak/worktrees/a2"),
            },
        ),
        (
            "call/transfer_root",
            VcsCall::TransferRoot {
                runner_id: "r1".to_owned(),
                tree_id: "t1".to_owned(),
            },
        ),
        (
            "call/sweep_transfers",
            VcsCall::SweepTransfers {
                repo: path("/w"),
                max_age_secs: 3600,
            },
        ),
        (
            "call/snapshot_base",
            VcsCall::SnapshotBase {
                parent_cwd: path("/w"),
                namespace: "ns".to_owned(),
                agent: "a2".to_owned(),
            },
        ),
        (
            "call/bundle_create",
            VcsCall::BundleCreate {
                repo: path("/w"),
                reference: "refs/plak/ns/transfers/a2".to_owned(),
                exclude: vec!["c0".to_owned()],
            },
        ),
        (
            "call/bundle_read",
            VcsCall::BundleRead {
                repo: path("/w"),
                id: "b-1".to_owned(),
                offset: 0,
                len: 1_048_576,
            },
        ),
        (
            "call/bundle_drop",
            VcsCall::BundleDrop {
                repo: path("/w"),
                id: "b-1".to_owned(),
            },
        ),
        (
            "call/bundle_write",
            VcsCall::BundleWrite {
                repo: path("/m"),
                id: "b-1".to_owned(),
                offset: 4,
                bytes: "00ff".to_owned(),
            },
        ),
        (
            "call/bundle_apply",
            VcsCall::BundleApply {
                repo: path("/m"),
                id: "b-1".to_owned(),
                digest: "d1".to_owned(),
                namespace: "ns".to_owned(),
                fetch: vec![("refs/a".to_owned(), "refs/b".to_owned())],
                pins: vec![("refs/c".to_owned(), "c1".to_owned())],
            },
        ),
        (
            "call/ref_commit",
            VcsCall::RefCommit {
                repo: path("/m"),
                reference: "refs/b".to_owned(),
            },
        ),
    ];
    let mut samples: Vec<(&'static str, String)> = calls
        .iter()
        .map(|(name, call)| (*name, json(call)))
        .collect();
    let landing = AdoptLanding {
        target_before: "c0:t0".to_owned(),
        target_after: "c1:t1".to_owned(),
        files_changed: 3,
        files: vec![
            ChangedPath {
                status: ChangeKind::Added,
                path: "a.rs".to_owned(),
                from: None,
            },
            ChangedPath {
                status: ChangeKind::Renamed,
                path: "b.rs".to_owned(),
                from: Some("old.rs".to_owned()),
            },
            ChangedPath {
                status: ChangeKind::TypeChanged,
                path: "c".to_owned(),
                from: None,
            },
        ],
        child_base: Some(snapshot(1)),
    };
    samples.extend([
        ("snapshot/git", json(&snapshot(1))),
        ("snapshot/jj", json(&snapshot(3))),
        (
            "minted_copy/fork",
            json(&MintedCopy {
                path: path("/w/.plak/worktrees/a2"),
                branch: Some("plak/t1/a2".to_owned()),
                base: snapshot(1),
            }),
        ),
        (
            "minted_copy/snapshot",
            json(&MintedCopy {
                path: path("/w/.plak/workspaces/a3"),
                branch: None,
                base: snapshot(2),
            }),
        ),
        ("owned_mint", json(&mint())),
        ("owned_adopt", json(&adopt(&[]))),
        (
            "owned_adopt/resolver_paths",
            json(&adopt(&["src/lib.rs".to_owned()])),
        ),
        ("adopt_landing", json(&landing)),
        (
            "adopt_failure/not_applicable",
            json(&AdoptFailure::NotApplicable("revert".to_owned())),
        ),
        (
            "adopt_failure/recovery_required",
            json(&AdoptFailure::RecoveryRequired("publish".to_owned())),
        ),
        ("adopt_failure/conflict", json(&conflict())),
        (
            "adopt_failure/target_changed",
            json(&AdoptFailure::TargetChanged("c2:t2".to_owned())),
        ),
        (
            "adopt_failure/unavailable",
            json(&AdoptFailure::Unavailable("no git".to_owned())),
        ),
        (
            "answer/adopt_landed",
            json(&Ok::<_, VcsError>(Ok::<_, AdoptFailure>(landing))),
        ),
        (
            "answer/adopt_failed",
            json(&Ok::<Result<AdoptLanding, _>, VcsError>(Err(conflict()))),
        ),
        (
            "answer/err",
            json(&Err::<bool, _>(VcsError::mint_unavailable(
                "the runner does not serve this workspace",
            ))),
        ),
        ("vcs_error/mint_failed", json(&VcsError::mint_failed("x"))),
        ("vcs_error/seal_failed", json(&VcsError::seal_failed("x"))),
        ("vcs_error/hook_failed", json(&VcsError::hook_failed("x"))),
        (
            "vcs_error/recovery_required",
            json(&VcsError::new(VcsErrorKind::RecoveryRequired, "x")),
        ),
        (
            "vcs_error/static_coverage",
            json(&VcsError::reclamation_refused(
                ReclamationRefusal::StaticCoverage,
                "x",
            )),
        ),
        (
            "vcs_error/changed_after_seal",
            json(&VcsError::reclamation_refused(
                ReclamationRefusal::ChangedAfterSeal,
                "x",
            )),
        ),
        (
            "refresh_preparation/unchanged",
            json(&RefreshPreparation::Unchanged),
        ),
        (
            "refresh_preparation/skipped",
            json(&RefreshPreparation::Skipped("busy".to_owned())),
        ),
        (
            "refresh_preparation/conflict",
            json(&RefreshPreparation::Conflict(vec![ConflictPath {
                path: "a".to_owned(),
                kind: "binary".to_owned(),
            }])),
        ),
        (
            "refresh_preparation/ready",
            json(&RefreshPreparation::Ready(Box::new(refresh_plan()))),
        ),
        (
            "refresh_preparation/ready_conflicts",
            json(&RefreshPreparation::Ready(Box::new(RefreshPlan {
                request: RefreshRequest {
                    conflicts: true,
                    ..refresh_request()
                },
                conflicts: vec![ConflictPath {
                    path: "a".to_owned(),
                    kind: "contents".to_owned(),
                }],
                ..refresh_plan()
            }))),
        ),
        (
            "refresh_applied/refreshed",
            json(&RefreshApplied::Refreshed),
        ),
        (
            "refresh_applied/abandoned",
            json(&RefreshApplied::Abandoned("moved".to_owned())),
        ),
        (
            "bundle_facts",
            json(&BundleFacts {
                id: "b-1".to_owned(),
                digest: "d1".to_owned(),
                len: 42,
            }),
        ),
    ]);
    samples
}

#[test]
fn every_call_and_dto_keeps_its_pinned_bytes() {
    let samples = samples();
    let names = |pins: &[(&str, &str)]| {
        pins.iter()
            .map(|(name, _)| name.to_string())
            .collect::<Vec<_>>()
    };
    let actual: Vec<(&str, &str)> = samples
        .iter()
        .map(|(name, json)| (*name, json.as_str()))
        .collect();
    assert_eq!(
        names(&actual),
        names(VCS_PINS),
        "every sample has exactly one pin"
    );
    for ((name, json), (_, pinned)) in actual.iter().zip(VCS_PINS) {
        assert_eq!(json, pinned, "{name}");
    }
}

/// Each call decodes from its pinned bytes and encodes back to them, so a
/// field the runner reads is a field the tree writes.
#[test]
fn every_pinned_call_round_trips() {
    let calls = VCS_PINS
        .iter()
        .filter(|(name, _)| name.starts_with("call/"));
    let mut effects = 0;
    for (name, pinned) in calls {
        let call: VcsCall =
            serde_json::from_str(pinned).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(serde_json::to_string(&call).unwrap(), *pinned, "{name}");
        effects += usize::from(call.is_effect());
    }
    assert_eq!(effects, 15, "the effect calls");
    // An adopt intent a Tree stored before conflict hand-off, revert and the
    // conflict flag were retired keeps these fields: its operation row resends
    // the call verbatim, so a runner still decodes it, and still answers a
    // conflict with a candidate.
    let earlier = concat!(
        r#"{"op":"adopt","request":{"resolution_refusal":null,"#,
        r#""revert":{"before":"r0","after":"r1","restore_bases":[["a2","b1"]]},"#,
        r#""accept_conflicts":false,"conflict_pin":null,"resolver_paths":[],"#,
        r#""resolved_source":null,"target_path":"/w","child_path":"/c","base_commit":"b1","#,
        r#""base_change_id":null,"candidate":{"history_left_base":false,"commit":"c1","#,
        r#""content":"t1","change_id":null},"expected_target":null,"namespace":"ns","#,
        r#""candidate_id":"cand-a2-1","source_agent_id":"a2"}}"#,
    );
    assert!(serde_json::from_str::<VcsCall>(earlier).is_ok());
    let answer = r#"{"Conflict":{"paths":[],"candidate":null}}"#;
    assert!(serde_json::from_str::<AdoptFailure>(answer).is_ok());
    // An unknown field is a different call, not this one with extra input.
    let extra = r#"{"op":"label","path":"/w","extra":1}"#;
    assert!(serde_json::from_str::<VcsCall>(extra).is_err());
}
