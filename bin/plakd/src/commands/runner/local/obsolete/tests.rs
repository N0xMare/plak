use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use plakous::runner::protocol::{Bind, Hello, HostFrame, RunnerFrame, VersionTriple, frame};
use serde_json::{Value, json};

use super::*;

#[test]
fn upgrade_preflight_refuses_a_terminal_on_a_triple_keyed_old_socket() {
    preflight_checks_old_socket(false, refuse_obsolete_jobs);
}

#[test]
fn upgrade_preflight_refuses_another_hosts_terminal_on_the_machine_runner() {
    preflight_checks_old_socket(true, refuse_obsolete_jobs);
}

#[test]
fn check_obsolete_verb_applies_the_upgrade_preflight() {
    preflight_checks_old_socket(true, check_verb);
    preflight_checks_old_socket(false, check_verb);
}

#[test]
fn check_obsolete_verb_refuses_foreground_work_without_jobs() {
    let root = tempfile::tempdir().unwrap();
    let (paths, socket, version) = old_socket(root.path(), false);
    let peer = serve(
        UnixListener::bind(&socket).unwrap(),
        &socket,
        version,
        vec![(true, json!([]))],
        false,
    );
    let failure = check_verb(&paths).unwrap_err();
    assert!(failure.message().contains("still has work"), "{failure}");
    peer.join().unwrap();
}

#[test]
fn check_obsolete_verb_treats_a_dead_endpoint_with_a_free_lock_as_settled() {
    let root = tempfile::tempdir().unwrap();
    let (paths, socket, _) = old_socket(root.path(), true);
    drop(UnixListener::bind(&socket).unwrap());
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(socket.with_extension("lock"), b"").unwrap();
    check_verb(&paths).unwrap();
}

#[test]
fn check_obsolete_verb_refuses_an_unverifiable_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let (paths, socket, _) = old_socket(root.path(), false);
    let _listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    let failure = check_verb(&paths).unwrap_err();
    assert!(failure.message().contains("cannot verify"), "{failure}");
}

#[test]
fn a_runner_home_without_a_host_identity_inspects_its_machine_runner() {
    let root = tempfile::tempdir().unwrap();
    let (paths, socket, version) = old_socket(root.path(), true);
    std::fs::remove_file(paths.home().join("host-id")).unwrap();
    let peer = serve_as(
        UnixListener::bind(&socket).unwrap(),
        &socket,
        version,
        vec![(false, json!([{"terminal": true}])), (false, json!([]))],
        true,
        true,
    );
    let failure = check_verb(&paths).unwrap_err();
    assert!(
        failure.message().contains("unconsumed terminals"),
        "{failure}"
    );
    check_verb(&paths).unwrap();
    peer.join().unwrap();
    assert!(
        !paths.home().join("host-id").exists(),
        "inspection writes no identity"
    );
}

#[test]
fn a_home_local_runner_still_needs_the_host_identity() {
    let root = tempfile::tempdir().unwrap();
    let (paths, socket, _) = old_socket(root.path(), false);
    std::fs::remove_file(paths.home().join("host-id")).unwrap();
    let _listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let failure = check_verb(&paths).unwrap_err();
    assert!(failure.message().contains("host identity"), "{failure}");
}

fn check_verb(paths: &PlakPaths) -> CliResult<()> {
    let mut out = Vec::new();
    crate::commands::runner::run(
        paths,
        crate::commands::runner::RunnerCommand::CheckObsolete,
        &mut out,
    )?;
    assert_eq!(out, b"no older runner protocol holds work\n");
    Ok(())
}

const LOCAL_ID: &str = "00000000-0000-0000-0000-000000000001";

/// A protocol 9 daemon socket path under the home-local or machine builds.
fn old_socket(root: &Path, machine: bool) -> (PlakPaths, PathBuf, VersionTriple) {
    let paths = PlakPaths::resolve(Some(root.as_os_str()), None).unwrap();
    std::fs::create_dir_all(paths.home()).unwrap();
    std::fs::write(paths.home().join("host-id"), LOCAL_ID).unwrap();
    let mut version = VersionTriple::current("source", "fixture");
    version.protocol = 9;
    let directory = root
        .join(if machine {
            "runner/builds"
        } else {
            "host/runner"
        })
        .join(daemon::triple_key(&version))
        .join("run");
    std::fs::create_dir_all(&directory).unwrap();
    if machine {
        std::fs::write(
            directory.join("../version.json"),
            serde_json::to_vec(&version).unwrap(),
        )
        .unwrap();
    }
    let socket = directory.join(if machine { "s.sock" } else { "r.sock" });
    (paths, socket, version)
}

fn preflight_checks_old_socket(machine: bool, check: fn(&PlakPaths) -> CliResult<()>) {
    let root = tempfile::tempdir().unwrap();
    let (paths, socket, version) = old_socket(root.path(), machine);
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = serve(
        listener,
        &socket,
        version,
        vec![(false, json!([{"terminal": true}])), (false, json!([]))],
        machine,
    );
    let failure = check(&paths).unwrap_err();
    assert!(
        failure.message().contains("unconsumed terminals"),
        "{failure}"
    );
    check(&paths).unwrap();
    peer.join().unwrap();
}

/// Answers one inspection per `(foreground, jobs)` reply, in order.
fn serve(
    listener: UnixListener,
    socket: &Path,
    version: VersionTriple,
    replies: Vec<(bool, Value)>,
    machine: bool,
) -> std::thread::JoinHandle<()> {
    serve_as(listener, socket, version, replies, machine, false)
}

/// As `serve`; `ephemeral` accepts any fresh uuid in a machine inspection.
fn serve_as(
    listener: UnixListener,
    socket: &Path,
    version: VersionTriple,
    replies: Vec<(bool, Value)>,
    machine: bool,
    ephemeral: bool,
) -> std::thread::JoinHandle<()> {
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::thread::spawn(move || {
        for (foreground, jobs) in replies {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            send(
                &mut stream,
                &RunnerFrame::Hello(Hello {
                    version: version.clone(),
                    binary_id: None,
                    runner_id: "source".into(),
                    instance: "source".into(),
                    boot_id: "boot".into(),
                    machine_id: None,
                    descriptor: Value::Null,
                    capabilities: Vec::new(),
                    path: None,
                    home: None,
                    job_bound: 1,
                }),
            );
            assert!(
                matches!(receive(&mut stream), HostFrame::Bind(Bind { inspect: true, version: requested, host_id, .. })
                    if (if ephemeral {
                        machine && host_id != LOCAL_ID && uuid::Uuid::parse_str(&host_id).is_ok()
                    } else {
                        host_id == LOCAL_ID
                    }) && requested.protocol == 9 && (!machine || requested == version))
            );
            let HostFrame::Lines { request_id } = receive(&mut stream) else {
                panic!("expected inspection")
            };
            send(
                &mut stream,
                &RunnerFrame::Lines {
                    request_id,
                    lines: vec![LineStatus {
                        host_id: if machine { "other-host" } else { LOCAL_ID }.into(),
                        line: "line".into(),
                        owner: None,
                        adopted: false,
                        foreground,
                        jobs: json!({"jobs": jobs}),
                    }],
                },
            );
        }
    })
}

fn send(stream: &mut UnixStream, reply: &RunnerFrame) {
    stream.write_all(&frame::encode(reply).unwrap()).unwrap();
}

fn receive(stream: &mut UnixStream) -> HostFrame {
    let mut size = [0; 4];
    stream.read_exact(&mut size).unwrap();
    let mut body = vec![0; u32::from_be_bytes(size) as usize];
    stream.read_exact(&mut body).unwrap();
    frame::decode(&body).unwrap()
}
