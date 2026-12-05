use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use plakous::runner::protocol::{Bind, Hello, HostFrame, RunnerFrame, VersionTriple, frame};
use serde_json::{Value, json};

use super::*;

#[test]
fn upgrade_preflight_refuses_a_terminal_on_a_triple_keyed_old_socket() {
    preflight_checks_old_socket(false);
}

#[test]
fn upgrade_preflight_refuses_another_hosts_terminal_on_the_machine_runner() {
    preflight_checks_old_socket(true);
}

fn preflight_checks_old_socket(machine: bool) {
    const LOCAL_ID: &str = "00000000-0000-0000-0000-000000000001";
    let root = tempfile::tempdir().unwrap();
    let paths = PlakPaths::resolve(Some(root.path().as_os_str()), None).unwrap();
    std::fs::write(paths.home().join("host-id"), LOCAL_ID).unwrap();
    let mut version = VersionTriple::current("source", "fixture");
    version.protocol = 9;
    let directory = root
        .path()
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
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let peer = std::thread::spawn(move || {
        for jobs in [json!([{"terminal": true}]), json!([])] {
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
                    if host_id == LOCAL_ID && requested.protocol == 9 && (!machine || requested == version))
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
                        foreground: false,
                        jobs: json!({"jobs": jobs}),
                    }],
                },
            );
        }
    });
    let failure = refuse_obsolete_jobs(&paths).unwrap_err();
    assert!(
        failure.message().contains("unconsumed terminals"),
        "{failure}"
    );
    refuse_obsolete_jobs(&paths).unwrap();
    peer.join().unwrap();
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
