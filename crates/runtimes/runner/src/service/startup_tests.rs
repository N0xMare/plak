//! A daemon may be constructed before the daemon it replaces records its
//! last owner floor, so it reloads its floors once it holds the lock.

#![allow(clippy::unwrap_used, reason = "isolated daemon startup fixtures")]

use super::*;
use crate::{FileOwnerFloors, Floor, OwnerFloors, RunnerIdentity, RunnerOptions};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::Arc;

fn private_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn replacement(root: &Path, path: &Path) -> (RunnerService, Arc<FileOwnerFloors>) {
    let floors = Arc::new(FileOwnerFloors::open(path).unwrap());
    let environment = ExecutionEnvironment::host(
        plakous_tools::ExecutionEnvironmentScope::Run(
            "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        ),
        root,
        ".",
        plakous_tools::ExecutionEnvironmentConfig::default(),
    )
    .unwrap();
    let service = RunnerService::with_options(
        environment,
        RunnerIdentity {
            runner_id: RunnerId::new("startup-fixture").unwrap(),
            version: VersionTriple::current("test", "debug"),
            boot_id: "boot".into(),
            binary_id: None,
        },
        RunnerOptions {
            floors: Some(floors.clone()),
            ..RunnerOptions::default()
        },
    )
    .unwrap();
    (service, floors)
}

fn owner(fence: u64) -> LineOwner {
    LineOwner {
        line: "line".into(),
        branch: "branch".into(),
        generation: 1,
        fence,
    }
}

#[tokio::test]
async fn a_daemon_reloads_owner_floors_recorded_before_it_took_the_lock() {
    let root = private_root();
    let run = root.path().join("run");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&run)
        .unwrap();
    let path = root.path().join("owners.json");
    let socket = run.join("runner.sock");
    let incumbent_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(socket.with_extension("lock"))
        .unwrap();
    incumbent_lock.lock().unwrap();
    let incumbent = FileOwnerFloors::open(&path).unwrap();
    incumbent
        .record(
            "home",
            &Floor {
                owner: owner(1),
                holder: "source".into(),
            },
        )
        .unwrap();
    let (service, floors) = replacement(root.path(), &path);
    let latest = Floor {
        owner: owner(3),
        holder: "destination".into(),
    };
    let serving = crate::daemon::serve_socket(
        service.clone(),
        &socket,
        Duration::from_secs(300),
        mpsc::channel(1).1,
    );
    tokio::pin!(serving);
    tokio::select! {
        biased;
        result = &mut serving => panic!("the replacement must wait for its incumbent: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    assert!(!socket.exists());
    // The incumbent's last record is later than the replacement's cache and
    // its first attempt at the lock.
    incumbent.record("home", &latest).unwrap();
    incumbent_lock.unlock().unwrap();
    tokio::select! {
        result = &mut serving => panic!("startup ended before binding: {result:?}"),
        () = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !socket.exists() { tokio::task::yield_now().await; }
            }).await.unwrap();
        } => {}
    }
    assert_eq!(floors.load(), [("home".into(), latest.clone())]);
    {
        let mut tables = lock(&service.inner.tables);
        assert_eq!(tables.owner("home", "line"), Some((owner(3), false)));
        // The cached owner would accept this compare-and-swap.
        assert!(matches!(
            tables.transfer("home", "foreign", "stale".into(), Some(&owner(1)), owner(2)),
            RunnerFrame::StaleOwner { .. }
        ));
    }
    std::fs::remove_file(&socket).unwrap();
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn unreadable_owner_floors_refuse_to_serve() {
    for missing in [false, true] {
        let root = private_root();
        let path = root.path().join("owners.json");
        let floor = Floor {
            owner: owner(3),
            holder: "source".into(),
        };
        FileOwnerFloors::open(&path)
            .unwrap()
            .record("home", &floor)
            .unwrap();
        let (service, floors) = replacement(root.path(), &path);
        if missing {
            std::fs::remove_file(&path).unwrap();
        } else {
            std::fs::write(&path, b"not an owner floor document").unwrap();
        }
        let socket = root.path().join("run/runner.sock");
        assert!(matches!(
            crate::daemon::serve_socket(service, &socket, Duration::ZERO, mpsc::channel(1).1).await,
            Err(crate::daemon::DaemonError::Io(_))
        ));
        assert!(!socket.exists());
        assert_eq!(floors.load(), [("home".into(), floor)]);
    }
}
