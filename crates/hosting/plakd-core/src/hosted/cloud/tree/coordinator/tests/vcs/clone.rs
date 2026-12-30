//! A project's repository cloned at session start, over the real runner.

use super::*;

const PROMPT: &str = "00000000-0000-4000-8000-0000000000c1";

/// A tree created to clone `<root>/plak.git` to `<root>/plak`, with one
/// prompt already sent. Without `remote` the address names nothing.
fn cloning(remote: bool) -> (Fixture, TreeCoordinator<NativeDatabase>) {
    let root = tempfile::tempdir().unwrap();
    if remote {
        let made = std::process::Command::new("git")
            .args(["clone", "--quiet", "--bare"])
            .arg(git_repo().path())
            .arg(root.path().join("plak.git"))
            .status()
            .unwrap();
        assert!(made.success());
    }
    let path = root.path().canonicalize().unwrap();
    let repository = Repository::parse(&format!("file://{}/plak.git", path.display())).unwrap();
    let roster = RosterInput::test_working_set("fixture-tuple");
    let (fixture, tree) = Fixture::created(root, roster, path.join("plak"), Some(repository));
    let accepted = send(&tree, "home", 2, root_submission(PROMPT, "go"), 11).settlement;
    assert_eq!(accepted, Settlement::Applied(json!(PROMPT)));
    (fixture, tree)
}

/// The transcript a client attaches to, as `(kind, name or text, state,
/// detail)` rows.
fn transcript(tree: &TreeCoordinator<NativeDatabase>) -> Vec<Value> {
    let read = serde_json::from_value(json!({
        "attachment": 1, "generation": "2", "seq": 1, "from_start": true,
    }))
    .unwrap();
    let view = serde_json::to_value(tree.wire_attach(ID, &read).unwrap().unwrap()).unwrap();
    let snapshot: Value = serde_json::from_str(view["frames"][0].as_str().unwrap()).unwrap();
    snapshot["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["row"].clone())
        .collect()
}

fn directory(tree: &TreeCoordinator<NativeDatabase>) -> Value {
    tree.directory().unwrap().unwrap().projection.body.unwrap()
}

/// Whether each control the tree now sends its lines creates one.
fn creates(tree: &TreeCoordinator<NativeDatabase>, now: i64) -> Vec<bool> {
    tree.alarm(now)
        .unwrap()
        .into_iter()
        .map(|delivery| {
            matches!(
                decode::<LineControl>(&delivery.envelope.body),
                Ok(LineControl::Create { .. })
            )
        })
        .collect()
}

fn names(fixture: &Fixture) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(&fixture.repo)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_clone_is_the_first_step_and_the_root_starts_in_it() {
    local(async {
        let (fixture, tree) = cloning(true);
        let host = fixture.host(&tree, 100);
        let rows = transcript(&tree);
        assert_eq!(rows[0]["kind"], "tool", "{rows:?}");
        assert_eq!(rows[0]["name"], "clone_repository");
        assert_eq!(rows[0]["state"], "running");
        assert_eq!(creates(&tree, 100), [] as [bool; 0], "nothing starts yet");
        assert_eq!(directory(&tree)["busy"], true);
        let machine = json!(["fixture-runner"]);
        assert_eq!(directory(&tree)["working_runners"], machine);
        assert_eq!(directory(&tree)["cloned"], false);

        settle_stages(&tree, &host).await;
        assert_eq!(names(&fixture), ["plak", "plak.git"]);
        let seed = std::fs::read_to_string(fixture.repo.join("plak/SEED.txt")).unwrap();
        assert_eq!(seed, "seed\n");
        let rows = transcript(&tree);
        assert_eq!(rows[0]["name"], "clone_repository", "{rows:?}");
        assert_eq!(rows[0]["state"], "done");

        let now = host.now.get();
        assert_eq!(creates(&tree, now), [true]);
        assert_eq!(directory(&tree)["cloned"], false, "no line is there yet");
        drain(&tree, &fixture.dir, now);
        assert_eq!(directory(&tree)["cloned"], true);
        assert_eq!(directory(&tree)["busy"], false);
        assert_eq!(directory(&tree)["working_runners"], json!([]));
        let sent = tree.alarm(now).unwrap().remove(0);
        let command: CommandEffect = decode(&sent.envelope.body).unwrap();
        assert_eq!(command.command.command_id, PROMPT);
        assert_eq!(command.command.text, "go");
    });
}

#[test]
fn every_crash_point_of_a_clone_leaves_one_clone() {
    for cut in [VcsCut::Recorded, VcsCut::Sent, VcsCut::Answered] {
        for restarted in [false, true] {
            local(async move {
                let (fixture, tree) = cloning(true);
                let host = fixture.host(&tree, 100);
                host.cut.set(Some(cut));
                tree.run_vcs(&host).await.unwrap();
                assert_eq!(host.cut.get(), None, "{cut:?} was reached");
                assert_eq!(open_stages(&tree).len(), 1, "{cut:?}");
                drop(tree);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if restarted {
                    fixture.runner.restart();
                }
                let (tree, host) = fixture.reopen(200);
                settle_stages(&tree, &host).await;
                assert_eq!(names(&fixture), ["plak", "plak.git"], "{cut:?}");
                assert_eq!(transcript(&tree)[0]["state"], "done", "{cut:?}");
                assert_eq!(creates(&tree, host.now.get()), [true], "{cut:?}");
            });
        }
    }
}

#[test]
fn a_failed_clone_says_why_and_leaves_nothing() {
    local(async {
        let (fixture, tree) = cloning(false);
        let host = fixture.host(&tree, 100);
        settle_stages(&tree, &host).await;
        assert_eq!(names(&fixture), [] as [String; 0]);
        let rows = transcript(&tree);
        assert_eq!(rows[0]["state"], "failed", "{rows:?}");
        let detail = rows[0]["detail"].as_str().unwrap();
        assert!(
            detail.contains("does not appear to be a git repository"),
            "{detail}"
        );
        // The prompt that waited is told, and nothing is started.
        let told = rows.last().unwrap().to_string();
        assert!(told.contains("the repository was not cloned"), "{rows:?}");
        let origin = tree.store.read_with(|tx| {
            let last =
                "SELECT origin FROM operator_notices ORDER BY anchor DESC,ordinal DESC LIMIT 1";
            Ok(tx.optional(last, &[], |row| Ok(row.text(0)?.to_owned()))?)
        });
        let named = format!(r#"{{"message":"{PROMPT}"}}"#);
        assert_eq!(origin.unwrap(), Some(named));
        assert_eq!(creates(&tree, host.now.get()), [] as [bool; 0]);
        assert_eq!(directory(&tree)["busy"], false);
        assert_eq!(directory(&tree)["cloned"], false);
        assert!(tree.close_for_delete(host.now.get(), &[]).unwrap());
    });
}

#[test]
fn a_runner_too_old_to_clone_is_named_as_that() {
    local(async {
        let (fixture, tree) = cloning(true);
        fixture.runner.home.take();
        fixture.runner.restart();
        let host = fixture.host(&tree, 100);
        settle_stages(&tree, &host).await;
        let rows = transcript(&tree);
        assert_eq!(rows[0]["state"], "failed", "{rows:?}");
        let detail = rows[0]["detail"].as_str().unwrap();
        assert!(detail.contains("update plak-runner"), "{detail}");
        assert_eq!(
            fixture.runner.effects(),
            [] as [String; 0],
            "nothing was sent"
        );
        assert_eq!(names(&fixture), ["plak.git"]);
    });
}

#[test]
fn a_session_is_deleted_while_its_clone_runs() {
    local(async {
        let (fixture, tree) = cloning(true);
        let host = fixture.host(&tree, 100);
        // The runner has the clone, and the tree has no answer yet.
        host.cut.set(Some(VcsCut::Answered));
        tree.run_vcs(&host).await.unwrap();
        assert!(tree.close_for_delete(100, &[]).unwrap());
        assert_eq!(
            tree.lines_after_close(100).unwrap(),
            None,
            "it is unsettled"
        );
        settle_stages(&tree, &host).await;
        let now = host.now.get();
        assert_eq!(creates(&tree, now), [] as [bool; 0], "no line is created");
        assert!(tree.lines_after_close(now).unwrap().is_some());
        // The clone the runner finished is whole and stays.
        assert_eq!(names(&fixture), ["plak", "plak.git"]);
    });
}

/// Whatever the runner was not sent, or can prove it never ran, is not
/// cloned for a session that is gone.
#[test]
fn a_session_deleted_before_its_clone_started_clones_nothing() {
    // Never dispatched, or dispatched and lost on its way.
    for lost in [None, Some(VcsCut::Recorded), Some(VcsCut::Sent)] {
        local(async move {
            let (fixture, tree) = cloning(true);
            let host = fixture.host(&tree, 100);
            host.cut.set(lost);
            host.offline.set(lost.is_none());
            tree.run_vcs(&host).await.unwrap();
            assert_eq!(fixture.runner.effects(), [] as [String; 0]);
            assert!(tree.close_for_delete(100, &[]).unwrap());
            if lost.is_none() {
                assert_eq!(open_stages(&tree), [] as [String; 0]);
                assert_eq!(tree.vcs_due(i64::MAX).unwrap(), [] as [String; 0]);
                assert_eq!(transcript(&tree)[0]["state"], "failed");
                assert!(tree.lines_after_close(100).unwrap().is_some());
            }
            host.offline.set(false);
            host.now.set(1_000_000);
            settle_stages(&tree, &host).await;
            assert_eq!(names(&fixture), ["plak.git"], "{lost:?}");
            let now = host.now.get();
            assert_eq!(creates(&tree, now), [] as [bool; 0]);
            assert!(tree.lines_after_close(now).unwrap().is_some());
        });
    }
}
