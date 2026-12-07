use std::sync::Barrier;

use super::*;

fn fixture_source(binary: &[u8]) -> tempfile::TempDir {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("plakd"), binary).unwrap();
    source
}

pub(crate) fn publish_fixture(home: &Path, binary: &[u8]) -> (PathBuf, String) {
    let source = fixture_source(binary);
    let files = shipping::collect(source.path()).unwrap();
    let id = shipping::snapshot_id(&files);
    let path = Layout::from_home(home, Flavor::Release)
        .unwrap()
        .publish(source.path(), &files, &id, None)
        .unwrap();
    (path, id)
}

#[test]
fn maintainer_snapshot_publishes_an_owner_read_only_deploy_manifest() {
    const CHILD_HOME: &str = "PLAK_TEST_SNAPSHOT_MANIFEST_HOME";
    const MANIFEST: &[u8] = b"deploy manifest fixture\n";
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let source = fixture_source(b"candidate");
        let files = shipping::collect(source.path()).unwrap();
        let id = shipping::snapshot_id(&files);
        Layout::from_home(Path::new(&home), Flavor::Maintainer)
            .unwrap()
            .publish(source.path(), &files, &id, Some(MANIFEST))
            .unwrap();
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new("sh")
        .args(["-c", "umask 022 && exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("snapshot_install::tests::maintainer_snapshot_publishes_an_owner_read_only_deploy_manifest")
        .env(CHILD_HOME, home.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let root = home.path().join(".local/lib/plak/maintainer");
    let snapshot = fs::read_dir(root).unwrap().next().unwrap().unwrap().path();
    let manifest = snapshot.join(maintainer::MANIFEST);
    assert_eq!(fs::read(&manifest).unwrap(), MANIFEST);
    assert_eq!(fs::metadata(&manifest).unwrap().mode() & 0o7777, 0o400);
}

#[test]
fn concurrent_same_bytes_publish_one_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let start = Barrier::new(2);
    let (first, second) = std::thread::scope(|threads| {
        let publish = || {
            start.wait();
            publish_fixture(&home, b"candidate")
        };
        let first = threads.spawn(publish);
        let second = threads.spawn(publish);
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_eq!(first, second);
    assert_eq!(fs::read_dir(first.0.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn physical_install_roots_allow_linked_home_local_and_lib() {
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let home = base.join("home");
    let shared = base.join("local");
    let library = base.join("library");
    for dir in [&home, &shared, &library] {
        fs::create_dir(dir).unwrap();
    }
    let linked_home = base.join("login");
    symlink(&home, &linked_home).unwrap();
    symlink(&shared, home.join(".local")).unwrap();
    symlink(&library, shared.join("lib")).unwrap();
    let (snapshot, id) = publish_fixture(&linked_home, b"candidate");
    assert_eq!(snapshot, library.join("plak/release").join(id));
    let layout = Layout::from_home(&linked_home, Flavor::Release).unwrap();
    layout.link(&snapshot, None, false).unwrap();
    assert_eq!(
        fs::read_link(shared.join("bin/plakd")).unwrap(),
        snapshot.join("plakd")
    );
}

#[test]
fn source_links_are_repaired_without_creating_cargo_entries_or_touching_foreign_ones() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let (snapshot, _) = publish_fixture(&home, b"candidate");
    let mut layout = Layout::from_home(&home, Flavor::Release).unwrap();
    layout.cargo_bin = home.join("cargo/bin");
    ensure(&layout.cargo_bin).unwrap();
    ensure(&layout.bin).unwrap();
    let target = home.join("build");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("plakd"), b"source target").unwrap();
    symlink(target.join("plakd"), layout.bin.join("plakd")).unwrap();
    let foreign = layout.cargo_bin.join("plakd");
    fs::write(&foreign, b"not ours").unwrap();
    let installed = || fs::read_link(layout.bin.join("plakd")).unwrap();
    let error = layout.link(&snapshot, Some(&target), true).unwrap_err();
    assert!(error.message().contains("refusing to replace non-Plak"));
    assert_eq!(installed(), target.join("plakd"));
    assert_eq!(fs::read(&foreign).unwrap(), b"not ours");
    fs::remove_file(&foreign).unwrap();
    symlink(target.join("plakd"), layout.cargo_bin.join("plakd")).unwrap();
    let obsolete = layout.bin.join("monty");
    symlink(layout.root.join("maintainer/old/monty"), &obsolete).unwrap();
    let retired = layout.bin.join("plakous-js-host");
    symlink(
        layout
            .root
            .join("sidecars/plakous-js-host/old/plakous-js-host"),
        &retired,
    )
    .unwrap();
    layout.link(&snapshot, Some(&target), true).unwrap();
    assert!(fs::symlink_metadata(&retired).is_err());
    assert_eq!(installed(), snapshot.join("plakd"));
    assert_eq!(
        fs::read_link(layout.cargo_bin.join("plakd")).unwrap(),
        snapshot.join("plakd")
    );
    assert_eq!(fs::read_dir(&layout.cargo_bin).unwrap().count(), 1);
    assert!(fs::symlink_metadata(&obsolete).is_err());
    symlink(home.join("unrelated"), &obsolete).unwrap();
    layout.link(&snapshot, Some(&target), true).unwrap();
    assert_eq!(fs::read_link(&obsolete).unwrap(), home.join("unrelated"));
}
