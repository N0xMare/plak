use std::path::Path;

use super::*;
use plakd::home::paths::PlakPaths;
use plakous_host_protocol::wire::RequestRefusal;
use rusqlite::{Connection, OpenFlags};

pub(super) fn start_verification(command: &mut std::process::Command, socket: &Path) -> Host {
    let (child, lines) = spawn_host(command.args(["host", "--verify-only"]).arg(socket));
    let mut recent = Vec::new();
    loop {
        let line = lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|error| panic!("verification startup: {error}; {recent:?}"));
        if line.starts_with("plakd host: verification only on ") {
            break;
        }
        recent.push(line);
    }
    Host {
        child: Some(child),
        socket: socket.to_path_buf(),
        lines,
    }
}

#[test]
fn verification_socket_reads_archives_and_never_changes_feed_or_receipts() {
    let fixture = Fixture::new(&json!({"version":1,"steps":[{"output":{"text":ANSWER}}]}));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("root was not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "seed runtime history", ANSWER);
    profiles::wait_idle(&mut client, &session);
    let Outcome::Ok(Answer::Created {
        session: archived,
        node: archived_node,
        ..
    }) = client.request(
        4,
        new_session_request(
            &fixture.workspace(),
            None,
            "00000000-0000-4000-8000-0000000000a2",
        ),
    )
    else {
        panic!("archive fixture was not created");
    };
    assert_ne!(session, archived);
    assert_eq!(
        client.request(
            5,
            Op::ArchiveSession {
                session: archived.clone(),
                archived: true
            }
        ),
        Outcome::Ok(Answer::ArchiveUpdated {
            session: archived.clone(),
            archived: true
        })
    );
    stop(&mut host);

    let paths = PlakPaths::explicit(fixture.home());
    let before = history(&paths.runtime_database());
    assert!(!before.feed.is_empty() && !before.receipts.is_empty());
    // Staging checkpoints the candidate. This fixture uses a regular host
    // to seed native history, so checkpoint its product WAL before sealing it.
    let database = Connection::open(paths.product_database()).unwrap();
    let busy: i64 = database
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy, 0);
    drop(database);
    let socket = fixture.root.join("verify.sock");
    let web = fixture.root.join("web.sock");
    let conflicting = fixture
        .base_command()
        .args(["host", "--verify-only"])
        .arg(&socket)
        .args(["--web", &format!("unix:{}", web.display())])
        .output()
        .unwrap();
    assert!(!conflicting.status.success());
    assert!(!web.exists() && !socket.exists());
    let inside = fixture.home().join("verify.sock");
    let refused = fixture
        .base_command()
        .args(["host", "--verify-only"])
        .arg(&inside)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("outside PLAK_HOME"));
    assert!(!inside.exists());
    std::fs::write(&socket, b"keep").unwrap();
    let occupied = fixture
        .base_command()
        .args(["host", "--verify-only"])
        .arg(&socket)
        .output()
        .unwrap();
    assert!(!occupied.status.success());
    assert_eq!(std::fs::read(&socket).unwrap(), b"keep");
    std::fs::remove_file(&socket).unwrap();

    let pending = paths.product_database().with_extension("sqlite3-wal");
    std::fs::write(&pending, b"uncheckpointed").unwrap();
    let refused = fixture
        .base_command()
        .args(["host", "--verify-only"])
        .arg(&socket)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("without SQLite sidecars"));
    assert!(!socket.exists());
    std::fs::remove_file(pending).unwrap();

    let image = state_image(&paths.state_dir());
    #[cfg(target_os = "linux")]
    let runtime_watch = watch_runtime(&paths.runtime_database());
    let mut verifying = start_verification(&mut fixture.base_command(), &socket);
    assert!(!paths.host_socket().exists() && !web.exists());
    let mut operator = Client::connect(&verifying);
    assert_eq!(
        operator
            .rows(1)
            .iter()
            .map(|row| &row.session)
            .collect::<Vec<_>>(),
        [&session]
    );
    let Outcome::Ok(Answer::Sessions { rows }) = operator.request(
        2,
        Op::ListSessions {
            workspace: None,
            runner: None,
            include_archived: true,
        },
    ) else {
        panic!("could not list archived rows");
    };
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|row| row.session == archived && row.archived)
    );
    for (id, op) in [
        Op::Attach { node: node.clone() },
        Op::Attach {
            node: archived_node,
        },
        new_session(&fixture.workspace()),
        Op::Intent {
            client_id: Some(uuid::Uuid::new_v4().to_string().parse().unwrap()),
            attachment,
            intent: SessionIntent::Prompt(Draft::from("must not enter runtime")),
            blobs: Vec::new(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches!(
            operator.request(3 + id as u64, op),
            Outcome::Refused(RequestRefusal::SessionUnavailable { .. })
        ));
    }
    stop(&mut verifying);
    assert!(!socket.exists());
    #[cfg(target_os = "linux")]
    assert_runtime_unopened(runtime_watch);
    assert!(
        state_image(&paths.state_dir()) == image,
        "verifier changed the state image"
    );
    assert_eq!(history(&paths.runtime_database()), before);

    let mut normal = start(&fixture);
    let mut client = Client::connect(&normal);
    client.attach(1, &node);
    stop(&mut normal);
}

fn state_image(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn collect(
        root: &Path,
        directory: &Path,
        image: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if entry.file_type().unwrap().is_dir() {
                image.insert(relative, None);
                collect(root, &path, image);
            } else {
                image.insert(relative, Some(std::fs::read(path).unwrap()));
            }
        }
    }
    let mut image = std::collections::BTreeMap::new();
    collect(root, root, &mut image);
    image
}

#[cfg(target_os = "linux")]
fn watch_runtime(path: &Path) -> rustix::fd::OwnedFd {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let watch = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&watch, path, WatchFlags::OPEN).unwrap();
    watch
}

#[cfg(target_os = "linux")]
fn assert_runtime_unopened(watch: rustix::fd::OwnedFd) {
    let mut buffer = [std::mem::MaybeUninit::uninit(); 512];
    let mut events = rustix::fs::inotify::Reader::new(watch, &mut buffer);
    assert!(
        matches!(events.next(), Err(rustix::io::Errno::AGAIN)),
        "verification opened the runtime database"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct History {
    feed: Vec<FeedRow>,
    receipts: Vec<(String, Vec<u8>)>,
}

type FeedRow = (String, i64, Vec<u8>, Vec<u8>);

fn history(path: &Path) -> History {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let feed = db
        .prepare(
            "SELECT session_id, seq, record, integrity FROM session_feed ORDER BY session_id, seq",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let receipts = db
        .prepare(
            "SELECT checkpoint_id, receipt_integrity FROM commit_receipts ORDER BY checkpoint_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    History { feed, receipts }
}

#[test]
fn upgrade_signal_delivers_cross_key_stop_on_the_control_socket() {
    let fixture = Fixture::new(&json!({"version":1,"steps":[]}));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    // A response proves registration for lifecycle delivery, not just Welcome.
    assert_eq!(client.request(1, Op::Ping), Outcome::Ok(Answer::Pong));
    stop_with(&mut host, "-USR2");
    let mut noticed = false;
    loop {
        match client.try_read_wire_line() {
            Ok(line) => {
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                if frame["frame"] == "host_lifecycle" {
                    assert_eq!(frame["phase"], "stopping");
                    assert_eq!(frame["reason"], "cross_key_upgrade");
                    noticed = true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => panic!("control socket did not close: {error}"),
        }
    }
    assert!(noticed, "upgrade stop must arrive before EOF");
}
