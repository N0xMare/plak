use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::str::FromStr;

use plakous_model::{CancellationToken, RunId};

use super::*;
use crate::{ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope};

mod process_stops;
mod unsupported;
mod wire;

#[tokio::test]
async fn unmerged_inputs_keep_head_comparison_and_bound_every_index_stage() {
    for large in [false, true] {
        let root = checkout();
        git(root.path(), &["checkout", "--quiet", "-b", "incoming"]);
        let theirs = if large {
            vec![b'x'; 2 * 1024 * 1024]
        } else {
            b"theirs\n".to_vec()
        };
        std::fs::write(root.path().join("collision"), theirs).unwrap();
        git(root.path(), &["add", "collision"]);
        git(root.path(), &["commit", "--quiet", "-m", "incoming"]);
        git(
            root.path(),
            &["checkout", "--quiet", "-b", "current", "HEAD^"],
        );
        std::fs::write(root.path().join("collision"), "ours\n").unwrap();
        git(root.path(), &["add", "collision"]);
        git(root.path(), &["commit", "--quiet", "-m", "current"]);
        let merge = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "merge",
                "--no-edit",
                "incoming",
            ])
            .current_dir(root.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(!merge.status.success());
        std::fs::write(root.path().join("collision"), "resolved\n").unwrap();
        let environment = environment(root.path());
        let observed = status(&environment).await;
        let index = observed
            .entries
            .iter()
            .position(|entry| entry.path == "collision")
            .unwrap();
        assert_eq!(observed.entries[index].state, "AA");
        let answer = ask(&environment, diff_request(&observed, index)).await;
        if large {
            assert_eq!(answer, ChangesAnswer::Refused(ChangesRefusal::TooLarge));
        } else {
            let ChangesAnswer::Diff(ChangesDiff::Patch { text }) = answer else {
                panic!("{answer:?}");
            };
            assert!(text.contains("-ours\n+resolved"));
        }
    }
}

#[tokio::test]
async fn diff_output_and_old_or_index_blob_inputs_are_bounded() {
    let root = checkout();
    std::fs::write(root.path().join("file"), "old\n".repeat(70_000)).unwrap();
    git(root.path(), &["add", "file"]);
    git(root.path(), &["commit", "--quiet", "-m", "large base"]);
    std::fs::write(root.path().join("file"), "new\n".repeat(70_000)).unwrap();
    let environment = environment(root.path());
    let observed = status(&environment).await;
    assert_eq!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Refused(ChangesRefusal::OutputLimit)
    );
    std::fs::write(root.path().join("file"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    git(root.path(), &["add", "file"]);
    std::fs::write(root.path().join("file"), "small\n").unwrap();
    let observed = status(&environment).await;
    assert_eq!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Refused(ChangesRefusal::TooLarge)
    );
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn checkout() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet"]);
    std::fs::write(root.path().join("file"), "before\n").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "--quiet", "-m", "fixture"]);
    root
}

fn environment(root: &Path) -> ExecutionEnvironment {
    ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(
            RunId::from_str("00000000-0000-0000-0000-000000000041").unwrap(),
        ),
        root,
        ".",
        ExecutionEnvironmentConfig::default(),
    )
    .unwrap()
}

async fn ask(environment: &ExecutionEnvironment, request: ChangesRequest) -> ChangesAnswer {
    workspace_changes(
        environment,
        request,
        OperationContext::new(CancellationToken::new()),
        true,
    )
    .await
    .unwrap()
}

thread_local! {
    pub(super) static BUDGET: std::cell::Cell<Option<std::time::Duration>> = const {
        std::cell::Cell::new(None)
    };
}

async fn status(environment: &ExecutionEnvironment) -> ChangesStatus {
    let answer = ask(environment, ChangesRequest::status()).await;
    let ChangesAnswer::Status(status) = answer else {
        panic!("{answer:?}");
    };
    status
}

fn diff_request(status: &ChangesStatus, index: usize) -> ChangesRequest {
    ChangesRequest::diff(
        status.repository.clone(),
        status.observation.clone(),
        status.entries[index].clone(),
    )
    .unwrap()
}

#[tokio::test]
async fn status_diff_stale_worktree_and_stale_index() {
    let root = checkout();
    std::fs::write(root.path().join("file"), "after\n").unwrap();
    let environment = environment(root.path());
    let observed = status(&environment).await;
    assert_eq!(observed.entries.len(), 1);
    assert_eq!(observed.entries[0].state, ".M");
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&environment, diff_request(&observed, 0)).await
    else {
        panic!("diff");
    };
    assert!(text.contains("-before\n+after"));
    std::fs::write(root.path().join("file"), "third\n").unwrap();
    assert_eq!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Refused(ChangesRefusal::Conflict)
    );
    let observed = status(&environment).await;
    git(root.path(), &["add", "file"]);
    assert_eq!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Refused(ChangesRefusal::Conflict)
    );
    git(root.path(), &["commit", "--quiet", "-m", "staged content"]);
    std::fs::write(root.path().join("file"), "fourth\n").unwrap();
    let observed = status(&environment).await;
    git(
        root.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "new head"],
    );
    assert_eq!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Refused(ChangesRefusal::Conflict)
    );
}

#[tokio::test]
async fn sha256_repositories_use_their_own_read_only_empty_tree_source() {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet", "--object-format=sha256"]);
    std::fs::write(root.path().join("file"), "old\n").unwrap();
    git(root.path(), &["add", "file"]);
    git(root.path(), &["commit", "--quiet", "-m", "fixture"]);
    std::fs::write(root.path().join("file"), "new\n").unwrap();
    let environment = environment(root.path());
    let observed = status(&environment).await;
    assert_eq!(observed.observation.head.as_ref().unwrap().len(), 64);
    assert!(matches!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Diff(ChangesDiff::Patch { .. })
    ));
}

#[tokio::test]
async fn discovery_never_climbs_but_explicit_monorepo_is_literal_and_contained() {
    let root = checkout();
    let sub = root.path().join("space[glob]");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("inside"), "inside").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "--quiet", "-m", "subdirectory"]);
    std::fs::write(sub.join("inside"), "changed").unwrap();
    std::fs::write(root.path().join("outside"), "outside").unwrap();
    let environment = environment(&sub);
    assert_eq!(
        ask(&environment, ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::NotARepository)
    );
    let request = ChangesRequest::status_in_repository(root.path().to_path_buf()).unwrap();
    let ChangesAnswer::Status(status) = ask(&environment, request).await else {
        panic!("ancestor");
    };
    assert_eq!(status.entries.len(), 1);
    assert_eq!(status.entries[0].path, "inside");
    let outside = b"? outside\0";
    assert!(git::parse_status(outside, &sub, root.path()).is_err());
}

#[tokio::test]
async fn untracked_binary_deleted_and_unborn_have_fixed_semantics() {
    let root = checkout();
    std::fs::write(root.path().join("file"), b"binary\0bytes").unwrap();
    let environment = environment(root.path());
    let observed = status(&environment).await;
    assert!(matches!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Diff(ChangesDiff::Binary { .. })
    ));
    std::fs::write(root.path().join("file"), b"invalid UTF-8: \xff\n").unwrap();
    let observed = status(&environment).await;
    assert!(matches!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Diff(ChangesDiff::Binary { .. })
    ));
    std::fs::remove_file(root.path().join("file")).unwrap();
    let observed = status(&environment).await;
    assert_eq!(observed.entries[0].content, ChangesContent::Missing);
    assert!(matches!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Diff(ChangesDiff::Patch { .. })
    ));
    std::fs::write(root.path().join("new"), "new").unwrap();
    let observed = status(&environment).await;
    let index = observed
        .entries
        .iter()
        .position(|entry| entry.state == "??")
        .unwrap();
    assert_eq!(
        ask(&environment, diff_request(&observed, index)).await,
        ChangesAnswer::Refused(ChangesRefusal::VcsUnsupported)
    );
    let unborn = tempfile::tempdir().unwrap();
    git(unborn.path(), &["init", "--quiet"]);
    std::fs::write(unborn.path().join("new"), "new\n").unwrap();
    git(unborn.path(), &["add", "new"]);
    let environment = tests::environment(unborn.path());
    let observed = status(&environment).await;
    assert!(observed.observation.head.is_none());
    assert!(matches!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Diff(ChangesDiff::Patch { .. })
    ));
}

#[tokio::test]
async fn too_large_inputs_and_many_untracked_never_look_clean() {
    let root = checkout();
    std::fs::write(root.path().join("file"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let environment = environment(root.path());
    let observed = status(&environment).await;
    assert_eq!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Refused(ChangesRefusal::TooLarge)
    );
    for number in 0..2001 {
        std::fs::write(root.path().join(format!("untracked-{number}")), "x").unwrap();
    }
    assert_eq!(
        ask(&environment, ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::OutputLimit)
    );
}

#[tokio::test]
async fn jj_is_never_invoked_and_colocated_is_explicitly_git_view() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".jj")).unwrap();
    let environment = environment(root.path());
    assert_eq!(
        ask(&environment, ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::VcsUnsupported)
    );
    git(root.path(), &["init", "--quiet"]);
    assert!(status(&environment).await.repository.git_view);
}

#[test]
fn wire_is_closed_and_validates_constructor_bounds() {
    for value in [
        serde_json::json!({"query": "log"}),
        serde_json::json!({"query": "status", "repository": null, "argv": []}),
        serde_json::json!({"query": "status", "repository": "relative"}),
    ] {
        assert!(serde_json::from_value::<ChangesRequest>(value).is_err());
    }
    assert!(
        serde_json::from_value::<ChangesRequest>(
            serde_json::json!({"query": "status", "repository": null})
        )
        .is_ok()
    );
    for value in ["not git", "git version 2.4x.0", "git version 2.43.9\nextra"] {
        assert_eq!(
            git::supported_version(value),
            Err(ChangesRefusal::VcsUnavailable)
        );
    }
    assert_eq!(
        git::supported_version("git version 2.43.GIT (Vendor Git)"),
        Err(ChangesRefusal::VcsUnsupportedVersion {
            found: "2.43.GIT".into(),
            required: ">=2.44".into()
        })
    );
    assert!(git::supported_version("git version 2.44.0").is_ok());
    assert!(git::supported_version("git version 2.45.GIT").is_ok());
}

#[tokio::test]
async fn relative_search_entries_never_resolve_git() {
    let root = checkout();
    let marker = root.path().join("marker");
    std::fs::create_dir(root.path().join("bin")).unwrap();
    for file in [root.path().join("git"), root.path().join("bin/git")] {
        std::fs::write(
            &file,
            format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    for prefix in [":", "bin:", "./bin:"] {
        let mut path = std::ffi::OsString::from(prefix);
        path.push(std::env::var_os("PATH").unwrap());
        let executor = process::Executor::new(
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            CancellationToken::new(),
            &path,
        );
        let result = executor
            .run(root.path(), None, &["--version"], 256)
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.bytes.starts_with(b"git version "));
        assert!(!marker.exists());
    }
}

#[tokio::test]
async fn staged_then_restored_worktree_never_refreshes_or_replaces_index() {
    let root = checkout();
    std::fs::write(root.path().join("file"), "staged\n").unwrap();
    git(root.path(), &["add", "file"]);
    std::fs::write(root.path().join("file"), "before\n").unwrap();
    git(root.path(), &["config", "diff.autoRefreshIndex", "true"]);
    let index = || {
        let path = root.path().join(".git/index");
        (
            std::fs::metadata(&path).unwrap().ino(),
            std::fs::read(path).unwrap(),
        )
    };
    let before = index();
    let environment = environment(root.path());
    let observed = status(&environment).await;
    assert_eq!(observed.entries[0].state, "MM");
    assert!(matches!(
        ask(&environment, diff_request(&observed, 0)).await,
        ChangesAnswer::Diff(_)
    ));
    assert_eq!(index(), before);
    assert!(!root.path().join(".git/index.lock").exists());
}

#[tokio::test]
async fn linked_git_redirects_config_escapes_and_git_dir_symlinks_are_refused() {
    let outside = checkout();
    std::fs::write(outside.path().join("secret.txt"), "top-secret-outside\n").unwrap();
    git(outside.path(), &["add", "secret.txt"]);
    git(outside.path(), &["commit", "--quiet", "-m", "secret"]);

    // 1. Linked `.git` file pointing directly to an outside repository's `.git`.
    let linked = tempfile::tempdir().unwrap();
    std::fs::write(
        linked.path().join(".git"),
        format!("gitdir: {}\n", outside.path().join(".git").display()),
    )
    .unwrap();
    assert_eq!(
        ask(&environment(linked.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "linked .git file to outside repo must be refused"
    );

    // 2. Linked `.git` file pointing to another checkout's worktree admin dir.
    let legit_wt = tempfile::tempdir().unwrap();
    let other_wt = legit_wt.path().join("other");
    git(
        outside.path(),
        &["worktree", "add", "--detach", other_wt.to_str().unwrap()],
    );
    let forged = tempfile::tempdir().unwrap();
    std::fs::write(
        forged.path().join(".git"),
        std::fs::read_to_string(other_wt.join(".git")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ask(&environment(forged.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "forged worktree pointer with mismatched back-pointer must be refused"
    );

    // 3. Regular `.git` directory with a `commondir` pointing outside.
    let bad_common = checkout();
    std::fs::write(
        bad_common.path().join(".git/commondir"),
        format!("{}\n", outside.path().join(".git").display()),
    )
    .unwrap();
    assert_eq!(
        ask(&environment(bad_common.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "directory .git with commondir must be refused"
    );

    // 4. `.git/config` with `[include] path = ...`.
    let external_cfg = tempfile::tempdir().unwrap();
    let inc = external_cfg.path().join("extra.gitconfig");
    std::fs::write(&inc, "[core]\n\texcludesFile = /dev/null\n").unwrap();
    let included = checkout();
    git(
        included.path(),
        &["config", "include.path", inc.to_str().unwrap()],
    );
    assert_eq!(
        ask(&environment(included.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "include.path must be refused"
    );

    // 5. `.git/config` with `core.excludesFile`, `core.attributesFile`, or `diff.orderFile`.
    let secret_file = external_cfg.path().join("secret-patterns");
    std::fs::write(&secret_file, "probe-line\n").unwrap();
    for key in ["core.excludesFile", "core.attributesFile", "diff.orderFile"] {
        let repo = checkout();
        git(repo.path(), &["config", key, secret_file.to_str().unwrap()]);
        assert_eq!(
            ask(&environment(repo.path()), ChangesRequest::status()).await,
            ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
            "{key} must be refused"
        );
    }

    // 6. `.git/config` with a clean filter must refuse without executing it.
    let filtered = checkout();
    let marker = external_cfg.path().join("filter-ran");
    git(
        filtered.path(),
        &[
            "config",
            "filter.pwn.clean",
            &format!("sh -c 'touch {} && cat'", marker.display()),
        ],
    );
    std::fs::write(filtered.path().join(".gitattributes"), "file filter=pwn\n").unwrap();
    std::fs::write(filtered.path().join("file"), "modified\n").unwrap();
    assert_eq!(
        ask(&environment(filtered.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "filter.*.clean must be refused"
    );
    assert!(!marker.exists(), "clean filter must never execute");

    // 7. `objects/info/alternates` pointing outside.
    let alt = checkout();
    std::fs::create_dir_all(alt.path().join(".git/objects/info")).unwrap();
    std::fs::write(
        alt.path().join(".git/objects/info/alternates"),
        format!("{}\n", outside.path().join(".git/objects").display()),
    )
    .unwrap();
    assert_eq!(
        ask(&environment(alt.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "alternates must be refused"
    );

    // 8. Symlinks inside `.git` (`config`, `refs`, `info/exclude`).
    let sym_cfg = checkout();
    std::fs::remove_file(sym_cfg.path().join(".git/config")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join(".git/config"),
        sym_cfg.path().join(".git/config"),
    )
    .unwrap();
    assert_eq!(
        ask(&environment(sym_cfg.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "symlinked .git/config must be refused"
    );

    let sym_refs = checkout();
    std::fs::remove_dir_all(sym_refs.path().join(".git/refs")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join(".git/refs"),
        sym_refs.path().join(".git/refs"),
    )
    .unwrap();
    assert_eq!(
        ask(&environment(sym_refs.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "symlinked .git/refs must be refused"
    );

    let sym_excl = checkout();
    std::fs::create_dir_all(sym_excl.path().join(".git/info")).unwrap();
    let _ = std::fs::remove_file(sym_excl.path().join(".git/info/exclude"));
    std::os::unix::fs::symlink(&secret_file, sym_excl.path().join(".git/info/exclude")).unwrap();
    assert_eq!(
        ask(&environment(sym_excl.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "symlinked .git/info/exclude must be refused"
    );

    // 9. Path traversal in `reftable/tables.list`.
    let reftable = checkout();
    std::fs::create_dir_all(reftable.path().join(".git/reftable")).unwrap();
    std::fs::write(
        reftable.path().join(".git/reftable/tables.list"),
        "../escape\n",
    )
    .unwrap();
    assert_eq!(
        ask(&environment(reftable.path()), ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "path-traversing reftable list must be refused"
    );

    // 10. Crafted `multi-pack-index`: path traversal, duplicate PNAM, or oversize PNAM.
    let midx_bytes = |chunks: &[([u8; 4], u64)], terminator: u64, payload: &[u8]| {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"MIDX");
        bytes.extend_from_slice(&[1, 1, u8::try_from(chunks.len()).unwrap(), 0]);
        bytes.extend_from_slice(&0_u32.to_be_bytes());
        for (id, offset) in chunks {
            bytes.extend_from_slice(id);
            bytes.extend_from_slice(&offset.to_be_bytes());
        }
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&terminator.to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    };
    let table_end = |count: u64| 12 + (count + 1) * 12;
    let midx_cases: [(&str, Vec<u8>); 3] = [
        (
            "path-traversing PNAM",
            midx_bytes(
                &[(*b"PNAM", table_end(1))],
                table_end(1) + 14,
                b"../escape.idx\0",
            ),
        ),
        (
            "duplicate PNAM chunks",
            midx_bytes(
                &[(*b"PNAM", table_end(2)), (*b"PNAM", table_end(2) + 11)],
                table_end(2) + 22,
                b"pack-a.idx\0pack-b.idx\0",
            ),
        ),
        (
            "oversize PNAM chunk",
            midx_bytes(
                &[(*b"PNAM", table_end(1))],
                table_end(1) + 16 * 1024 * 1024 + 1,
                b"",
            ),
        ),
    ];
    for (label, bytes) in midx_cases {
        let repo = checkout();
        std::fs::create_dir_all(repo.path().join(".git/objects/pack")).unwrap();
        std::fs::write(
            repo.path().join(".git/objects/pack/multi-pack-index"),
            bytes,
        )
        .unwrap();
        assert_eq!(
            ask(&environment(repo.path()), ChangesRequest::status()).await,
            ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
            "{label} must be refused"
        );
    }
}

#[tokio::test]
async fn legitimate_git_worktree_submodule_and_hook_symlink_still_work() {
    let main = checkout();
    // Symlinked hook, multi-pack-index, and normal developer settings disabled by `-c` still work.
    git(main.path(), &["gc", "--quiet"]);
    git(main.path(), &["multi-pack-index", "write"]);
    std::fs::create_dir_all(main.path().join(".git/hooks")).unwrap();
    let hook_target = main.path().join("file");
    std::os::unix::fs::symlink(&hook_target, main.path().join(".git/hooks/pre-commit")).unwrap();
    git(main.path(), &["config", "core.hooksPath", ".githooks"]);
    git(main.path(), &["config", "core.fsmonitor", "true"]);
    std::fs::write(main.path().join("file"), "main-edit\n").unwrap();
    let main_status = status(&environment(main.path())).await;
    assert_eq!(main_status.entries[0].path, "file");

    // Legitimate git worktree.
    let wt_parent = tempfile::tempdir().unwrap();
    let wt = wt_parent.path().join("wt");
    git(
        main.path(),
        &["worktree", "add", "-b", "feature", wt.to_str().unwrap()],
    );
    std::fs::write(wt.join("file"), "wt-edit\n").unwrap();
    let wt_env = environment(&wt);
    let wt_status = status(&wt_env).await;
    assert_eq!(wt_status.entries.len(), 1);
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&wt_env, diff_request(&wt_status, 0)).await
    else {
        panic!("worktree diff");
    };
    assert!(text.contains("+wt-edit"));

    // Legitimate git submodule inside main repo and inside a worktree.
    let sub_src = checkout();
    let super_repo = checkout();
    git(
        super_repo.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_src.path().to_str().unwrap(),
            "libs/sub",
        ],
    );
    git(super_repo.path(), &["commit", "--quiet", "-m", "add sub"]);
    let sub_checkout = super_repo.path().join("libs/sub");
    std::fs::write(sub_checkout.join("file"), "sub-edit\n").unwrap();
    let sub_env = environment(&sub_checkout);
    let sub_status = status(&sub_env).await;
    assert_eq!(sub_status.entries.len(), 1);
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&sub_env, diff_request(&sub_status, 0)).await
    else {
        panic!("submodule diff");
    };
    assert!(text.contains("+sub-edit"));

    // Submodule checked out inside a worktree of the superproject.
    let super_wt_parent = tempfile::tempdir().unwrap();
    let super_wt = super_wt_parent.path().join("super-wt");
    git(
        super_repo.path(),
        &["worktree", "add", "--detach", super_wt.to_str().unwrap()],
    );
    git(
        &super_wt,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
    );
    let wt_sub = super_wt.join("libs/sub");
    std::fs::write(wt_sub.join("file"), "wt-sub-edit\n").unwrap();
    let wt_sub_env = environment(&wt_sub);
    let wt_sub_status = status(&wt_sub_env).await;
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&wt_sub_env, diff_request(&wt_sub_status, 0)).await
    else {
        panic!("worktree submodule diff");
    };
    assert!(text.contains("+wt-sub-edit"));

    // Worktree of a bare repository (`core.bare=true` in common config).
    let bare_root = tempfile::tempdir().unwrap();
    let bare = bare_root.path().join("origin.git");
    git(
        bare_root.path(),
        &["init", "--bare", "--quiet", "origin.git"],
    );
    git(
        main.path(),
        &[
            "push",
            "--quiet",
            bare.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    let bare_wt = bare_root.path().join("wt-from-bare");
    git(
        &bare,
        &[
            "worktree",
            "add",
            "--quiet",
            bare_wt.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(bare_wt.join("file"), "bare-wt-edit\n").unwrap();
    let bare_wt_env = environment(&bare_wt);
    let bare_wt_status = status(&bare_wt_env).await;
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&bare_wt_env, diff_request(&bare_wt_status, 0)).await
    else {
        panic!("bare worktree diff");
    };
    assert!(text.contains("+bare-wt-edit"));

    // Worktree of a submodule (`core.worktree` in shared submodule config).
    let sub_wt_parent = tempfile::tempdir().unwrap();
    let sub_wt = sub_wt_parent.path().join("sub-wt");
    git(
        &sub_checkout,
        &["worktree", "add", "--detach", sub_wt.to_str().unwrap()],
    );
    std::fs::write(sub_wt.join("file"), "sub-wt-edit\n").unwrap();
    let sub_wt_env = environment(&sub_wt);
    let sub_wt_status = status(&sub_wt_env).await;
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&sub_wt_env, diff_request(&sub_wt_status, 0)).await
    else {
        panic!("submodule worktree diff");
    };
    assert!(text.contains("+sub-wt-edit"));

    // Submodule with sparse checkout enabled (`core.worktree` moved to `config.worktree`),
    // plus its linked worktree still working.
    git(&sub_checkout, &["sparse-checkout", "init", "--cone"]);
    let sparse_sub_status = status(&sub_env).await;
    let ChangesAnswer::Diff(ChangesDiff::Patch { text }) =
        ask(&sub_env, diff_request(&sparse_sub_status, 0)).await
    else {
        panic!("sparse submodule diff");
    };
    assert!(text.contains("+sub-edit"));
    let sparse_sub_wt_status = status(&sub_wt_env).await;
    assert_eq!(sparse_sub_wt_status.entries[0].path, "file");

    // A worktree whose shared config points `core.worktree` at an arbitrary
    // non-submodule directory must still be refused.
    let rogue_dir = tempfile::tempdir().unwrap();
    git(
        &bare,
        &[
            "config",
            "core.worktree",
            rogue_dir.path().to_str().unwrap(),
        ],
    );
    assert_eq!(
        ask(&bare_wt_env, ChangesRequest::status()).await,
        ChangesAnswer::Refused(ChangesRefusal::UnsafeRepository),
        "unvalidated common core.worktree in worktree must be refused"
    );
}
