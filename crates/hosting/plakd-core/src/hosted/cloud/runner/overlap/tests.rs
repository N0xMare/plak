use super::*;

fn roots(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

fn pin<'a>(runner: &'a str, machine: &'a str, roots: &'a [String]) -> PinnedRoots<'a> {
    PinnedRoots {
        runner,
        machine,
        roots,
    }
}

#[test]
fn paths_overlap_by_component_not_by_text() {
    assert!(overlaps("/work", "/work/sub"));
    assert!(overlaps("/work/sub/", "/work"));
    assert!(overlaps("/work", "/work"));
    assert!(overlaps("/", "/anything"));
    // A shared text prefix is not containment.
    assert!(!overlaps("/work", "/workspace"));
    assert!(!overlaps("/a/b", "/a/c"));
    // Relative and traversing spellings overlap nothing and are not roots.
    assert!(!overlaps("work", "work"));
    assert!(!overlaps("/work/../etc", "/etc"));
    assert!(!valid_root("/work/./sub") && !valid_root("relative") && valid_root("/"));
}

#[test]
fn a_pin_nesting_another_runners_roots_on_its_machine_is_refused() {
    let existing = roots(&["/work/dev/src", "/srv/data"]);
    let guard = MachineOverlapGuard::new([pin("first", "machine", &existing)]);
    for candidate in [
        &["/work/dev"][..],
        &["/work/dev/src/plak"],
        &["/srv/data"],
        &["/"],
    ] {
        let candidate = roots(candidate);
        assert_eq!(
            guard.admit_pin(&pin("second", "machine", &candidate)),
            Err(PlacementReason::RunnerRootsOverlap {
                machine_id: "machine".into(),
                conflicting_runner: "first".into(),
                path: candidate[0].clone(),
            }),
            "{candidate:?}"
        );
    }
    // Disjoint roots on the same machine, nested roots on another machine,
    // and the same runner re-pairing its own roots are admitted.
    let disjoint = roots(&["/work/dev/other", "/srv/database"]);
    assert_eq!(
        guard.admit_pin(&pin("second", "machine", &disjoint)),
        Ok(())
    );
    assert_eq!(
        guard.admit_pin(&pin("second", "elsewhere", &existing)),
        Ok(())
    );
    assert_eq!(guard.admit_pin(&pin("first", "machine", &existing)), Ok(()));
}

#[test]
fn a_pin_without_machine_evidence_or_with_an_invalid_root_is_refused() {
    let guard = MachineOverlapGuard::default();
    let good = roots(&["/work"]);
    assert_eq!(
        guard.admit_pin(&pin("runner", "", &good)),
        Err(PlacementReason::RunnerNotPaired)
    );
    let bad = roots(&["/work", "/work/../etc"]);
    assert_eq!(
        guard.admit_pin(&pin("runner", "machine", &bad)),
        Err(PlacementReason::RunnerNotPaired)
    );
}

#[test]
fn a_workspace_another_runner_on_its_machine_consents_to_is_refused() {
    let first = roots(&["/work/dev"]);
    let second = roots(&["/srv"]);
    let remote = roots(&["/opt"]);
    let guard = MachineOverlapGuard::new([
        pin("first", "machine", &first),
        pin("second", "machine", &second),
        pin("remote", "elsewhere", &remote),
    ]);
    assert_eq!(
        guard.admit_workspace("first", "machine", "/srv/app"),
        Err(PlacementReason::RunnerRootsOverlap {
            machine_id: "machine".into(),
            conflicting_runner: "second".into(),
            path: "/srv/app".into(),
        })
    );
    // Its own roots, a path no neighbour consents to, and a path only a
    // runner on another machine consents to are admitted.
    assert_eq!(
        guard.admit_workspace("first", "machine", "/work/dev/x"),
        Ok(())
    );
    assert_eq!(
        guard.admit_workspace("second", "machine", "/srv/app"),
        Ok(())
    );
    assert_eq!(
        guard.admit_workspace("first", "machine", "/opt/app"),
        Ok(())
    );
}
