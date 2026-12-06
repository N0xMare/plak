//! Real-VCS conflict resolution, durable lineage and unrecorded pin cuts.
#![cfg(feature = "test-support")]
#![allow(clippy::unwrap_used, reason = "deterministic real-VCS law fixtures")]

use plakd::test_hooks::contracts::orchestration::store::SqliteTreeStore;
use plakd::test_hooks::contracts::orchestration::{
    protocol::{
        AdoptCandidateRequest, CandidateId, ListAgentsRequest, SpawnAgentRequest, Tier,
        TopologyErrorCode, WorkspaceIdRequest, WriterMode,
    },
    tree::{CandidateKind, ProductAgentTree, TreeStore},
};
#[cfg(feature = "jj")]
use plakd::test_hooks::contracts::workspace::vcs_fixtures::jj_available;
use plakd::test_hooks::contracts::workspace::{
    occupancy_vcs::{AdoptFailure, SystemVcs},
    vcs_fixtures::{git_repo, jj_repo},
};
use std::{path::Path, process::Command};

const BACKENDS: &[bool] = if cfg!(feature = "jj") {
    &[false, true]
} else {
    &[false]
};

struct Fixture {
    repo: tempfile::TempDir,
    tree: ProductAgentTree,
    source: CandidateId,
    child_path: std::path::PathBuf,
}

impl Fixture {
    fn new(jj: bool) -> Self {
        Self::with_binary(jj, false)
    }

    fn with_binary(jj: bool, binary: bool) -> Self {
        let repo = if jj { jj_repo() } else { git_repo() };
        let mut tree = ProductAgentTree::bootstrap_root_for_test(
            "conflict-tests",
            "root",
            "owner",
            repo.path().to_path_buf(),
            "selected-tuple",
            WriterMode::SingleLease,
        )
        .unwrap();
        let child = tree
            .spawn_agent(
                "root",
                &SpawnAgentRequest::test_named("implement", Tier::Mutate, "worker", "work")
                    .with_fork(),
                None,
            )
            .unwrap();
        let child_path = tree.node(&child.agent_id).unwrap().path.clone();
        std::fs::write(child_path.join("SEED.txt"), "child\n").unwrap();
        std::fs::write(repo.path().join("SEED.txt"), "parent\n").unwrap();
        if binary {
            std::fs::write(child_path.join("BINARY.dat"), b"child\0binary").unwrap();
            std::fs::write(repo.path().join("BINARY.dat"), b"parent\0binary").unwrap();
        }
        tree.record_turn_completed(&child.agent_id).unwrap();
        tree.settle_for_test();
        let source = tree
            .attempt(&child.agent_id)
            .unwrap()
            .candidate_id
            .clone()
            .unwrap();
        Self {
            repo,
            tree,
            source,
            child_path,
        }
    }

    fn conflict(&mut self) -> CandidateId {
        let error = self
            .tree
            .adopt_candidate("root", &request(&self.source, false), None)
            .unwrap_err();
        assert_eq!(error.code, TopologyErrorCode::MergeConflict);
        let candidate = self
            .tree
            .candidates()
            .values()
            .find(|row| row.kind == CandidateKind::Conflict)
            .unwrap();
        assert!(
            error.message.contains(candidate.candidate_id.as_str()),
            "{}",
            error.message
        );
        candidate.candidate_id.clone()
    }

    fn resolver(&mut self, conflict: &CandidateId, resolved: bool) -> CandidateId {
        self.resolve_with(conflict, |path| {
            if resolved {
                std::fs::write(path.join("SEED.txt"), "resolved\n").unwrap();
                // Marker examples outside the recorded conflict paths are ordinary work.
                std::fs::write(
                    path.join("EXAMPLE.txt"),
                    "<<<<<<< example\n>>>>>>> example\n",
                )
                .unwrap();
            }
        })
    }

    fn resolve_with(&mut self, conflict: &CandidateId, edit: impl FnOnce(&Path)) -> CandidateId {
        let mut spawn =
            SpawnAgentRequest::test_named("implement", Tier::Mutate, "resolver", "resolve")
                .with_fork();
        spawn.inputs = Some(vec![conflict.to_string()]);
        let child = self.tree.spawn_agent("root", &spawn, None).unwrap();
        let row = self.tree.workspace(&child.workspace.id).unwrap();
        assert_eq!(
            row.base_commit.as_ref(),
            Some(&self.tree.candidates()[conflict].base_commit)
        );
        assert_eq!(row.input_candidate_id.as_ref(), Some(conflict));
        let path = self.tree.node(&child.agent_id).unwrap().path.clone();
        assert!(
            std::fs::read_to_string(path.join("SEED.txt"))
                .unwrap()
                .contains("<<<<<<<")
        );
        edit(&path);
        self.tree.record_turn_completed(&child.agent_id).unwrap();
        self.tree.settle_for_test();
        let id = self
            .tree
            .attempt(&child.agent_id)
            .unwrap()
            .candidate_id
            .clone()
            .unwrap();
        assert_eq!(
            self.tree.candidates()[&id].resolves.as_ref(),
            Some(&self.source)
        );
        id
    }
}

fn request(id: &CandidateId, accept: bool) -> AdoptCandidateRequest {
    AdoptCandidateRequest {
        revert: false,
        candidate_id: id.clone(),
        accept_conflicts: accept,
        expected_target: None,
        evidence: None,
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[cfg(feature = "jj")]
fn jj_log(path: &Path, revision: &str, template: &str) -> String {
    jj(
        path,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            revision,
            "-T",
            template,
        ],
    )
}

#[cfg(feature = "jj")]
fn jj(path: &Path, args: &[&str]) -> String {
    let out = Command::new(std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into()))
        .current_dir(path)
        .env("JJ_CONFIG", "/dev/null")
        .args([
            "--no-pager",
            "--config",
            "user.name=plak",
            "--config",
            "user.email=plak@local",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[cfg(feature = "jj")]
fn jj_make_conflict(path: &Path, name: &str) {
    jj(path, &["status"]);
    let base = jj_log(path, "@", "commit_id");
    jj(path, &["new", &base]);
    std::fs::write(path.join(name), "left\n").unwrap();
    jj(path, &["status"]);
    let left = jj_log(path, "@", "commit_id");
    jj(path, &["new", &base]);
    std::fs::write(path.join(name), "right\n").unwrap();
    jj(path, &["status"]);
    let right = jj_log(path, "@", "commit_id");
    jj(path, &["new", &left, &right]);
    assert_eq!(jj_log(path, "@", "conflict"), "true");
}

#[test]
fn conflicting_adopt_pins_conflict_candidate_and_leaves_target_untouched() {
    let mut f = Fixture::new(false);
    let head = git(f.repo.path(), &["rev-parse", "HEAD"]);
    let index = git(f.repo.path(), &["write-tree"]);
    let conflict = f.conflict();
    let row = &f.tree.candidates()[&conflict];
    assert_eq!(row.source_candidate_id.as_ref(), Some(&f.source));
    assert_eq!(row.conflict_target.as_deref(), Some("root"));
    assert_eq!(row.conflict_paths[0].path, "SEED.txt");
    assert_eq!(
        git(
            f.repo.path(),
            &[
                "rev-parse",
                &format!(
                    "refs/plak/{}/candidates/{conflict}",
                    &plakd::test_hooks::contracts::workspace::occupancy_vcs::digest_text(
                        "conflict-tests"
                    )[..16]
                )
            ]
        ),
        row.commit
    );
    assert_eq!(
        git(f.repo.path(), &["rev-parse", &format!("{}^", row.commit)]),
        row.base_commit
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
        "parent\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.child_path.join("SEED.txt")).unwrap(),
        "child\n"
    );
    assert_eq!(git(f.repo.path(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(f.repo.path(), &["write-tree"]), index);
    let list = f
        .tree
        .list_agents(
            "root",
            &ListAgentsRequest {
                include_completed: Some(true),
                include_self: None,
                include_read: None,
            },
        )
        .unwrap();
    assert!(list.agents.iter().any(|row| {
        row["candidates"].as_array().is_some_and(|candidates| {
            candidates.iter().any(|candidate| {
                candidate["candidate_id"] == conflict.as_str()
                    && candidate["candidate_kind"] == "conflict"
                    && candidate["source_candidate"] == f.source.as_str()
            })
        })
    }));
}

#[test]
fn resolver_lands_resolution_when_target_moved_and_source_is_accepted_once() {
    for &jj in BACKENDS {
        resolver_lands_after_unrelated_edits(jj);
    }
}

fn resolver_lands_after_unrelated_edits(jj: bool) {
    let mut f = Fixture::new(jj);
    let conflict = f.conflict();
    let resolver = f.resolver(&conflict, true);
    let other_resolver = f.resolver(&conflict, true);
    std::fs::write(f.repo.path().join("LATER.txt"), "keep later work\n").unwrap();
    f.tree
        .adopt_candidate("root", &request(&resolver, false), None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
        "resolved\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("LATER.txt")).unwrap(),
        "keep later work\n"
    );
    assert_eq!(
        f.tree.candidates()[&f.source].adopted_via.as_ref(),
        Some(&resolver)
    );
    assert_eq!(
        f.tree.candidates()[&conflict].adopted_by.as_deref(),
        Some("root")
    );
    let source = &f.tree.candidates()[&f.source];
    assert_eq!(
        f.tree
            .workspace(&source.workspace_id)
            .unwrap()
            .base_commit
            .as_ref(),
        Some(&source.commit)
    );
    for id in [&f.source, &conflict, &resolver, &other_resolver] {
        let error = f
            .tree
            .adopt_candidate("root", &request(id, true), None)
            .unwrap_err();
        assert_eq!(error.code, TopologyErrorCode::AdoptNotApplicable);
    }
    assert!(
        std::fs::read_to_string(f.repo.path().join("EXAMPLE.txt"))
            .unwrap()
            .contains("<<<<<<<")
    );
    assert_lineage_reopens(&mut f);
}

fn assert_lineage_reopens(f: &mut Fixture) {
    let tmp = tempfile::tempdir().unwrap();
    let store = SqliteTreeStore::open(&tmp.path().join("tree.sqlite3")).unwrap();
    f.tree
        .acknowledge_revision(store.save_in_custody(&f.tree).unwrap());
    let reopened = ProductAgentTree::reopen(store.load("conflict-tests").unwrap().unwrap());
    assert_eq!(reopened.candidates(), f.tree.candidates());
    assert_eq!(reopened.workspaces(), f.tree.workspaces());
}

#[test]
fn resolver_with_markers_requires_accept_conflicts() {
    for &jj in BACKENDS {
        unresolved_resolver_needs_acceptance(jj);
    }
}

fn unresolved_resolver_needs_acceptance(jj: bool) {
    let mut f = Fixture::new(jj);
    let conflict = f.conflict();
    let resolver = f.resolver(&conflict, false);
    let error = f
        .tree
        .adopt_candidate("root", &request(&resolver, false), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert!(error.message.contains("unresolved markers"));
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
        "parent\n"
    );
    f.tree
        .adopt_candidate("root", &request(&resolver, true), None)
        .unwrap();
    assert!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt"))
            .unwrap()
            .contains("<<<<<<<")
    );
}

#[test]
fn resolver_uses_the_named_conflict_base_even_when_another_row_has_the_same_commit() {
    let mut f = Fixture::new(false);
    let conflict = f.conflict();
    let mut alias = f.tree.candidates()[&conflict].clone();
    alias.candidate_id = CandidateId::from_persisted("a-shadow".into());
    alias
        .base_commit
        .clone_from(&f.tree.candidates()[&f.source].base_commit);
    alias
        .base_content
        .clone_from(&f.tree.candidates()[&f.source].base_content);
    assert_ne!(
        alias.base_commit,
        f.tree.candidates()[&conflict].base_commit
    );
    f.tree.insert_candidate_for_test(alias);
    f.resolver(&conflict, true);
}

#[test]
fn resolver_followup_after_acceptance_seals_an_ordinary_delta() {
    use plakous_host_protocol::topology::{MessagePurpose, SendAgentMessageRequest};
    let mut f = Fixture::new(false);
    let conflict = f.conflict();
    let resolver = f.resolver(&conflict, true);
    let agent = f.tree.candidates()[&resolver].producing_agent_id.clone();
    let path = f.tree.node(&agent).unwrap().path.clone();
    f.tree
        .adopt_candidate("root", &request(&resolver, false), None)
        .unwrap();
    f.tree
        .send_agent_message(
            "root",
            &SendAgentMessageRequest {
                acknowledge_recovery: None,
                refresh: None,
                agent_id: agent.clone(),
                message: "a later ordinary edit".to_owned(),
                purpose: Some(MessagePurpose::Followup),
                priority: None,
                in_reply_to: None,
                output_schema_json: None,
            },
            None,
        )
        .unwrap();
    std::fs::write(path.join("NEXT.txt"), "later delta\n").unwrap();
    f.tree.record_turn_completed(&agent).unwrap();
    f.tree.settle_for_test();
    let next = f
        .tree
        .attempt(&agent)
        .unwrap()
        .candidate_id
        .clone()
        .unwrap();
    assert!(f.tree.candidates()[&next].resolves.is_none());
    f.tree
        .adopt_candidate("root", &request(&next, false), None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("NEXT.txt")).unwrap(),
        "later delta\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
        "resolved\n"
    );
}

#[test]
fn accept_conflicts_lands_markers_and_marks_source_adopted_via() {
    let mut f = Fixture::new(false);
    let conflict = f.conflict();
    let error = f
        .tree
        .adopt_candidate("root", &request(&conflict, false), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    f.tree
        .adopt_candidate("root", &request(&conflict, true), None)
        .unwrap();
    assert!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt"))
            .unwrap()
            .contains("<<<<<<<")
    );
    assert_eq!(
        f.tree.candidates()[&f.source].adopted_via.as_ref(),
        Some(&conflict)
    );
    assert!(
        f.tree
            .adopt_candidate("root", &request(&f.source, false), None)
            .unwrap_err()
            .message
            .contains("already adopted via")
    );
}

#[test]
fn accepting_a_later_conflict_preserves_the_resolvers_original_input_lineage() {
    use plakous_host_protocol::topology::{MessagePurpose, SendAgentMessageRequest};
    let mut f = Fixture::new(false);
    let k0 = f.conflict();
    let resolver = f.resolver(&k0, true);
    let agent = f.tree.candidates()[&resolver].producing_agent_id.clone();
    f.tree
        .adopt_candidate("root", &request(&resolver, false), None)
        .unwrap();
    f.tree
        .send_agent_message(
            "root",
            &SendAgentMessageRequest {
                acknowledge_recovery: None,
                refresh: None,
                agent_id: agent.clone(),
                message: "later change".into(),
                purpose: Some(MessagePurpose::Followup),
                priority: None,
                in_reply_to: None,
                output_schema_json: None,
            },
            None,
        )
        .unwrap();
    let path = f.tree.node(&agent).unwrap().path.clone();
    std::fs::write(path.join("SEED.txt"), "next child\n").unwrap();
    std::fs::write(f.repo.path().join("SEED.txt"), "next parent\n").unwrap();
    f.tree.record_turn_completed(&agent).unwrap();
    f.tree.settle_for_test();
    let next = f
        .tree
        .attempt(&agent)
        .unwrap()
        .candidate_id
        .clone()
        .unwrap();
    assert!(
        f.tree
            .adopt_candidate("root", &request(&next, false), None)
            .is_err()
    );
    let k1 = f
        .tree
        .candidates()
        .values()
        .find(|row| row.source_candidate_id.as_ref() == Some(&next))
        .unwrap()
        .candidate_id
        .clone();
    f.tree
        .adopt_candidate("root", &request(&k1, true), None)
        .unwrap();
    assert_eq!(
        f.tree.candidates()[&k0].adopted_via.as_ref(),
        Some(&resolver)
    );
    assert_eq!(f.tree.candidates()[&next].adopted_via.as_ref(), Some(&k1));
}

#[test]
fn conflict_candidate_refused_for_another_adopter() {
    let mut f = Fixture::new(false);
    let conflict = f.conflict();
    let mut other = ProductAgentTree::bootstrap_root_for_test(
        "other-tree",
        "other",
        "owner",
        f.repo.path().to_path_buf(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    other.insert_candidate_for_test(f.tree.candidates()[&f.source].clone());
    other.insert_candidate_for_test(f.tree.candidates()[&conflict].clone());
    let error = other
        .begin_adopt_for_test("other", &request(&conflict, true))
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::AdoptNotApplicable);
    assert!(error.message.contains("belongs to root's checkout"));
}

#[test]
fn retry_overwrites_unrecorded_conflict_pin_and_lineage_reopens() {
    let mut f = Fixture::new(false);
    let tmp = tempfile::tempdir().unwrap();
    let store = SqliteTreeStore::open(&tmp.path().join("tree.sqlite3")).unwrap();
    f.tree
        .acknowledge_revision(store.save_in_custody(&f.tree).unwrap());
    f.tree
        .begin_adopt_for_test("root", &request(&f.source, false))
        .unwrap();
    f.tree
        .acknowledge_revision(store.save_in_custody(&f.tree).unwrap());
    let ticket = f.tree.take_effects().adopts.remove(0);
    let failed = plakd::test_hooks::contracts::orchestration::tree::block_on_for_test(
        ticket.land(&SystemVcs),
    )
    .unwrap_err();
    let AdoptFailure::Conflict {
        candidate: Some(candidate),
        ..
    } = failed
    else {
        panic!("expected pinned textual conflict")
    };
    let first = candidate.snapshot.commit;
    // Nothing records the first pin. The retry reserves the same ordinal.
    f.tree = ProductAgentTree::reopen(store.load("conflict-tests").unwrap().unwrap());
    f.tree.settle_for_test();
    f.tree
        .begin_adopt_for_test("root", &request(&f.source, false))
        .unwrap();
    let retry = f.tree.take_effects().adopts.remove(0);
    let error = f
        .tree
        .begin_adopt_for_test("root", &request(&f.source, false))
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::WorkspaceRecoveryRequired);
    assert!(
        f.tree
            .finish_adopt(
                &retry,
                plakd::test_hooks::contracts::orchestration::tree::block_on_for_test(
                    retry.land(&SystemVcs)
                )
            )
            .is_err()
    );
    let conflict = f
        .tree
        .candidates()
        .values()
        .find(|row| row.kind == CandidateKind::Conflict)
        .unwrap()
        .candidate_id
        .clone();
    assert_eq!(f.tree.candidates()[&conflict].commit, first);
    assert!(conflict.as_str().ends_with("-x1"));
    f.tree
        .acknowledge_revision(store.save_in_custody(&f.tree).unwrap());
    let reopened = ProductAgentTree::reopen(store.load("conflict-tests").unwrap().unwrap());
    assert_eq!(reopened.candidates(), f.tree.candidates());
}

#[test]
fn non_textual_conflict_pins_nothing_and_lists_kinds() {
    let mut f = Fixture::with_binary(false, true);
    let error = f
        .tree
        .adopt_candidate("root", &request(&f.source, false), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert!(error.message.contains("SEED.txt (contents)"));
    assert!(error.message.contains("BINARY.dat (binary)"));
    assert_eq!(f.tree.candidates().len(), 1);
    assert!(
        !git(
            f.repo.path(),
            &["for-each-ref", "--format=%(refname)", "refs/plak/"]
        )
        .contains("-x")
    );
    assert_eq!(
        std::fs::read(f.repo.path().join("BINARY.dat")).unwrap(),
        b"parent\0binary"
    );
}

#[test]
fn conflict_accept_after_target_moved_conflicts_without_pinning_another_candidate() {
    for &jj in BACKENDS {
        conflict_accept_after_same_path_edit_is_refused(jj);
    }
}

fn conflict_accept_after_same_path_edit_is_refused(jj: bool) {
    let mut f = Fixture::new(jj);
    let conflict = f.conflict();
    std::fs::write(f.repo.path().join("SEED.txt"), "third state\n").unwrap();
    let error = f
        .tree
        .adopt_candidate("root", &request(&conflict, true), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert_eq!(f.tree.candidates().len(), 2);
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
        "third state\n"
    );
    assert!(f.tree.candidates()[&f.source].adopted_by.is_none());
}

#[test]
fn a_live_resolver_keeps_its_sources_workspace_referenced() {
    let mut f = Fixture::new(false);
    let conflict = f.conflict();
    let mut spawn =
        SpawnAgentRequest::test_named("implement", Tier::Mutate, "resolver", "resolve").with_fork();
    spawn.inputs = Some(vec![conflict.to_string()]);
    f.tree.spawn_agent("root", &spawn, None).unwrap();
    let workspace = f.tree.candidates()[&f.source].workspace_id.clone();
    let error = f
        .tree
        .discard_workspace(
            "root",
            &WorkspaceIdRequest {
                workspace_id: workspace,
            },
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::WorkspaceReferenced);
}

#[test]
#[cfg(feature = "jj")]
fn jj_conflict_pin_leaves_the_target_and_acceptance_keeps_first_class_conflicts() {
    assert!(
        jj_available(),
        "real jj is required for this integration law"
    );
    let mut f = Fixture::new(true);
    jj(f.repo.path(), &["status"]);
    let before = jj_log(f.repo.path(), "@", "commit_id");
    let conflict = f.conflict();
    assert_eq!(jj_log(f.repo.path(), "@", "commit_id"), before);
    // The pinned conflict and its base stay hidden; no scratch head remains.
    assert_eq!(
        jj_log(
            f.repo.path(),
            "visible_heads() ~ working_copies()",
            "commit_id"
        ),
        ""
    );
    let row = &f.tree.candidates()[&conflict];
    assert_eq!(row.conflict_paths[0].path, "SEED.txt");
    let namespace =
        plakd::test_hooks::contracts::workspace::occupancy_vcs::digest_text("conflict-tests");
    for (family, expected) in [
        ("candidates", &row.commit),
        ("candidate-bases", &row.base_commit),
    ] {
        assert_eq!(
            git(
                f.repo.path(),
                &[
                    "rev-parse",
                    &format!("refs/plak/{}/{family}/{conflict}", &namespace[..16])
                ]
            ),
            *expected,
        );
    }
    assert_eq!(
        git(f.repo.path(), &["rev-parse", &format!("{}^", row.commit)]),
        row.base_commit,
    );
    assert_eq!(
        std::fs::read(f.repo.path().join("SEED.txt")).unwrap(),
        b"parent\n"
    );
    assert_eq!(
        std::fs::read(f.child_path.join("SEED.txt")).unwrap(),
        b"child\n"
    );
    std::fs::write(f.repo.path().join("LATER.txt"), "keep\n").unwrap();
    f.tree
        .adopt_candidate("root", &request(&conflict, true), None)
        .unwrap();
    assert_eq!(jj_log(f.repo.path(), "@", "conflict"), "true");
    assert!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt"))
            .unwrap()
            .contains("<<<<<<<")
    );
    assert_eq!(
        std::fs::read(f.repo.path().join("LATER.txt")).unwrap(),
        b"keep\n"
    );
    assert_lineage_reopens(&mut f);
}

#[test]
#[cfg(feature = "jj")]
fn jj_mixed_binary_conflict_is_not_pinned() {
    let mut f = Fixture::with_binary(true, true);
    let error = f
        .tree
        .adopt_candidate("root", &request(&f.source, false), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert!(error.message.contains("BINARY.dat"));
    assert!(error.message.contains("SEED.txt"));
    assert_eq!(f.tree.candidates().len(), 1);
    assert_eq!(
        std::fs::read(f.repo.path().join("BINARY.dat")).unwrap(),
        b"parent\0binary"
    );
}

#[test]
#[cfg(feature = "jj")]
fn jj_resolver_mint_keeps_dirty_target_ancestry_independent() {
    check_jj_resolver_ancestry(false);
}

#[test]
#[cfg(feature = "jj")]
fn jj_resolver_mint_keeps_clean_target_ancestry_independent() {
    check_jj_resolver_ancestry(true);
}

#[cfg(feature = "jj")]
fn check_jj_resolver_ancestry(clean: bool) {
    let mut f = Fixture::new(true);
    if clean {
        jj(f.repo.path(), &["status"]);
    }
    let published = jj_log(f.repo.path(), "@", "commit_id");
    let change = jj_log(f.repo.path(), "@", "change_id");
    let conflict = f.conflict();
    let base = f.tree.candidates()[&conflict].base_commit.clone();
    // A dirty target is snapshotted in place: same change, never replaced.
    assert_eq!(jj_log(f.repo.path(), "@", "change_id"), change);
    if clean {
        assert_eq!(jj_log(f.repo.path(), "@", "commit_id"), published);
    }
    let published = jj_log(f.repo.path(), "@", "commit_id");
    // Force a distinct target rewrite without depending on timestamp resolution.
    jj(
        f.repo.path(),
        &["describe", "-m", "target described after pin"],
    );
    let current = jj_log(f.repo.path(), "@", "commit_id");
    assert_ne!(current, published);
    f.resolver(&conflict, true);
    assert_eq!(jj_log(f.repo.path(), "divergent()", "commit_id"), "");
    assert_eq!(jj_log(f.repo.path(), "@", "commit_id"), current);
    assert_ne!(jj_log(f.repo.path(), &base, "change_id"), change);
    assert_eq!(
        jj_log(
            f.repo.path(),
            &format!("@ & ancestors({base})"),
            "commit_id"
        ),
        ""
    );
}

#[test]
#[cfg(feature = "jj")]
fn jj_explicit_acceptance_refuses_new_native_conflicts_outside_resolver_paths() {
    let mut f = Fixture::new(true);
    let conflict = f.conflict();
    let resolver = f.resolve_with(&conflict, |path| {
        jj_make_conflict(path, "OTHER.txt");
        std::fs::write(path.join("SEED.txt"), "resolved\n").unwrap();
    });
    let error = f
        .tree
        .adopt_candidate("root", &request(&resolver, true), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert!(error.message.contains("OTHER.txt"));
    assert!(!f.repo.path().join("OTHER.txt").exists());
    assert_eq!(jj_log(f.repo.path(), "@", "conflict"), "false");
}

#[test]
#[cfg(feature = "jj")]
fn jj_resolver_with_raw_markers_in_a_resolved_file_requires_acceptance() {
    let mut f = Fixture::new(true);
    let conflict = f.conflict();
    let marker = "<<<<<<< unmatched marker\n";
    let resolver = f.resolve_with(&conflict, |path| {
        std::fs::write(path.join("SEED.txt"), marker).unwrap();
    });
    let row = &f.tree.candidates()[&resolver];
    assert_eq!(jj_log(f.repo.path(), &row.commit, "conflict"), "false");
    let error = f
        .tree
        .adopt_candidate("root", &request(&resolver, false), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert!(error.message.contains("unresolved markers"));
    f.tree
        .adopt_candidate("root", &request(&resolver, true), None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
        marker
    );
}

#[test]
#[cfg(feature = "jj")]
fn jj_revert_refuses_missing_or_changed_provenance() {
    for missing in [true, false] {
        let mut f = Fixture::new(true);
        let conflict = f.conflict();
        f.tree
            .adopt_candidate("root", &request(&conflict, true), None)
            .unwrap();
        let row = &f.tree.candidates()[&conflict];
        let before = row.target_before.as_deref().unwrap();
        let head = jj_log(f.repo.path(), "@", "commit_id");
        let markers = std::fs::read(f.repo.path().join("SEED.txt")).unwrap();
        let namespace =
            plakd::test_hooks::contracts::workspace::occupancy_vcs::digest_text("conflict-tests");
        let prefix = format!("refs/plak/{}/adopted/{conflict}", &namespace[..16]);
        if missing {
            git(
                f.repo.path(),
                &["update-ref", "-d", &format!("{prefix}-before")],
            );
        } else {
            git(
                f.repo.path(),
                &["update-ref", &format!("{prefix}-after"), before],
            );
        }
        let mut revert = request(&conflict, false);
        revert.revert = true;
        let error = f.tree.adopt_candidate("root", &revert, None).unwrap_err();
        assert_eq!(error.code, TopologyErrorCode::AdoptNotApplicable);
        assert!(
            error
                .message
                .contains("provenance pins are missing or changed")
        );
        assert_eq!(jj_log(f.repo.path(), "@", "commit_id"), head);
        assert_eq!(
            std::fs::read(f.repo.path().join("SEED.txt")).unwrap(),
            markers
        );
        assert_eq!(
            f.tree.candidates()[&conflict].adopted_by.as_deref(),
            Some("root")
        );
    }
}

#[test]
#[cfg(feature = "jj")]
fn jj_revert_restores_the_native_conflict_resolved_by_adoption() {
    let mut f = Fixture::new(true);
    jj_make_conflict(f.repo.path(), "OTHER.txt");
    let before = jj_log(f.repo.path(), "@", "commit_id");
    let markers = std::fs::read(f.repo.path().join("OTHER.txt")).unwrap();
    let child = f
        .tree
        .spawn_agent(
            "root",
            &SpawnAgentRequest::test_named("implement", Tier::Mutate, "resolve-existing", "work")
                .with_fork(),
            None,
        )
        .unwrap();
    let path = f.tree.node(&child.agent_id).unwrap().path.clone();
    std::fs::write(path.join("OTHER.txt"), "resolved\n").unwrap();
    f.tree.record_turn_completed(&child.agent_id).unwrap();
    f.tree.settle_for_test();
    let candidate = f
        .tree
        .attempt(&child.agent_id)
        .unwrap()
        .candidate_id
        .clone()
        .unwrap();
    f.tree
        .adopt_candidate("root", &request(&candidate, false), None)
        .unwrap();
    assert_eq!(jj_log(f.repo.path(), "@", "conflict"), "false");
    let mut revert = request(&candidate, false);
    revert.revert = true;
    f.tree.adopt_candidate("root", &revert, None).unwrap();
    assert_eq!(jj_log(f.repo.path(), "@", "conflict"), "true");
    let restored = jj_log(f.repo.path(), "@", "commit_id");
    assert_eq!(
        git(
            f.repo.path(),
            &["rev-parse", &format!("{restored}^{{tree}}")]
        ),
        git(f.repo.path(), &["rev-parse", &format!("{before}^{{tree}}")]),
    );
    assert_eq!(
        std::fs::read(f.repo.path().join("OTHER.txt")).unwrap(),
        markers
    );
}

#[test]
#[cfg(feature = "jj")]
fn jj_revert_refuses_to_undo_a_later_resolution_of_the_adopted_conflict() {
    let mut f = Fixture::new(true);
    let conflict = f.conflict();
    f.tree
        .adopt_candidate("root", &request(&conflict, true), None)
        .unwrap();
    std::fs::write(f.repo.path().join("SEED.txt"), "child\n").unwrap();
    let mut revert = request(&conflict, false);
    revert.revert = true;
    let error = f.tree.adopt_candidate("root", &revert, None).unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::MergeConflict);
    assert!(error.message.contains("SEED.txt"));
    assert_eq!(
        std::fs::read(f.repo.path().join("SEED.txt")).unwrap(),
        b"child\n"
    );
    assert_eq!(f.tree.candidates().len(), 2);
}

#[test]
fn reverting_a_conflict_or_resolver_restores_source_readoptability_and_both_bases() {
    for (jj, resolver) in BACKENDS
        .iter()
        .copied()
        .flat_map(|jj| [(jj, false), (jj, true)])
    {
        let mut f = Fixture::new(jj);
        let conflict = f.conflict();
        let accepted = if resolver {
            f.resolver(&conflict, true)
        } else {
            conflict.clone()
        };
        f.tree
            .adopt_candidate("root", &request(&accepted, !resolver), None)
            .unwrap();
        std::fs::write(f.repo.path().join("LATER.txt"), "later edit\n").unwrap();
        let mut revert = request(&accepted, false);
        revert.revert = true;
        f.tree.adopt_candidate("root", &revert, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(f.repo.path().join("SEED.txt")).unwrap(),
            "parent\n"
        );
        assert_eq!(
            std::fs::read_to_string(f.repo.path().join("LATER.txt")).unwrap(),
            "later edit\n"
        );
        for id in [&f.source, &accepted, &conflict] {
            let row = &f.tree.candidates()[id];
            assert!(row.adopted_by.is_none());
            assert!(row.adopted_via.is_none());
        }
        let source = &f.tree.candidates()[&f.source];
        assert_eq!(
            f.tree
                .workspace(&source.workspace_id)
                .unwrap()
                .base_commit
                .as_ref(),
            Some(&source.base_commit)
        );
        let accepted_row = &f.tree.candidates()[&accepted];
        if resolver {
            assert_eq!(
                f.tree
                    .workspace(&accepted_row.workspace_id)
                    .unwrap()
                    .base_commit
                    .as_ref(),
                Some(&accepted_row.base_commit)
            );
        }
        f.tree
            .adopt_candidate("root", &request(&accepted, !resolver), None)
            .unwrap();
        assert_eq!(
            f.tree.candidates()[&f.source].adopted_via.as_ref(),
            Some(&accepted)
        );
    }
}

#[test]
#[cfg(feature = "jj")]
fn jj_revert_restores_exact_prior_tree_and_preserves_provenance() {
    assert!(jj_available(), "real jj is required for this law");
    let mut f = Fixture::new(true);
    let conflict = f.conflict();
    f.tree
        .adopt_candidate("root", &request(&conflict, true), None)
        .unwrap();
    let row = &f.tree.candidates()[&conflict];
    let before = row.target_before.clone().unwrap();
    let after = row.merged_at.clone().unwrap();
    let mut revert = request(&conflict, false);
    revert.revert = true;
    f.tree.adopt_candidate("root", &revert, None).unwrap();
    assert_eq!(jj_log(f.repo.path(), "@", "conflict"), "false");
    let current = jj_log(f.repo.path(), "@", "commit_id");
    assert_eq!(
        git(
            f.repo.path(),
            &["rev-parse", &format!("{current}^{{tree}}")]
        ),
        git(f.repo.path(), &["rev-parse", &format!("{before}^{{tree}}")]),
    );
    let namespace =
        plakd::test_hooks::contracts::workspace::occupancy_vcs::digest_text("conflict-tests");
    for (suffix, expected) in [("before", before), ("after", after)] {
        assert_eq!(
            git(
                f.repo.path(),
                &[
                    "rev-parse",
                    &format!("refs/plak/{}/adopted/{conflict}-{suffix}", &namespace[..16])
                ]
            ),
            expected,
        );
    }
}

#[test]
fn same_tree_resolver_belongs_to_the_original_adopter() {
    let mut f = Fixture::new(false);
    let conflict = f.conflict();
    let mut snapshot = f.tree.current_epoch().clone();
    snapshot.max_depth = 3;
    snapshot
        .roster
        .get_mut(&plakous_host_protocol::topology::TemplateName::parse("orchestrate").unwrap())
        .unwrap()
        .max_tier = Tier::Mutate;
    f.tree.install_snapshot(snapshot);
    let c2 = f
        .tree
        .spawn_agent(
            "root",
            &SpawnAgentRequest::test_named("orchestrate", Tier::Mutate, "other", "work")
                .with_fork(),
            None,
        )
        .unwrap();
    let mut spawn =
        SpawnAgentRequest::test_named("implement", Tier::Mutate, "resolver", "resolve").with_fork();
    spawn.inputs = Some(vec![conflict.to_string()]);
    let resolver = f.tree.spawn_agent(&c2.agent_id, &spawn, None).unwrap();
    let path = f.tree.node(&resolver.agent_id).unwrap().path.clone();
    std::fs::write(path.join("SEED.txt"), "resolved\n").unwrap();
    f.tree.record_turn_completed(&resolver.agent_id).unwrap();
    f.tree.settle_for_test();
    let candidate = f
        .tree
        .attempt(&resolver.agent_id)
        .unwrap()
        .candidate_id
        .clone()
        .unwrap();
    let error = f
        .tree
        .adopt_candidate(&c2.agent_id, &request(&candidate, false), None)
        .unwrap_err();
    assert_eq!(error.code, TopologyErrorCode::AdoptNotApplicable);
    assert!(error.message.contains("belongs to root's checkout"));
}
