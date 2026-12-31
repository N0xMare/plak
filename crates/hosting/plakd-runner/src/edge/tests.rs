use super::*;
use plakous::runner::protocol::RunnerFrame;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::sync::Arc;
use tokio::io::duplex;

const HOME: &str = "00000000-0000-4000-8000-000000000001";

fn private_dir() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    temp
}

#[test]
fn only_one_edge_uplink_can_hold_a_runner_home() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();
    let first = lock_uplink(&root).unwrap();
    assert!(
        lock_uplink(&root)
            .unwrap_err()
            .message()
            .contains("already running")
    );
    drop(first);
    assert!(lock_uplink(&root).is_ok());
}

fn relay(machine: &str, home: &str) -> Relay {
    Relay::parse(&format!(
        "wss://edge.invalid/v1/test/{}/{home}",
        hex_digest(&Sha256::digest(machine))
    ))
    .unwrap()
}

#[test]
fn relay_url_accepts_wss_and_strictly_loopback_ip_ws() {
    let machine = hex_digest(&Sha256::digest("fixture-machine"));
    for valid in [
        format!("wss://edge.invalid/v1/test/{machine}/{HOME}"),
        format!("wss://127.0.0.1:8788/v1/test/{machine}/{HOME}"),
        format!("ws://127.0.0.1:8788/v1/test/{machine}/{HOME}"),
        format!("ws://127.0.0.1/v1/test/{machine}/{HOME}"),
        format!("ws://[::1]:8788/v1/test/{machine}/{HOME}"),
    ] {
        let parsed = Relay::parse(&valid).unwrap_or_else(|error| panic!("{valid}: {error}"));
        assert_eq!(parsed.is_plaintext_loopback(), valid.starts_with("ws://"));
    }
    for invalid in [
        format!("ws://example.com/v1/test/{machine}/{HOME}"),
        format!("ws://10.0.0.1:8788/v1/test/{machine}/{HOME}"),
        format!("ws://localhost:8788/v1/test/{machine}/{HOME}"),
        format!("ws://127.0.0.2:8788/v1/test/{machine}/{HOME}"),
        format!("ws://0.0.0.0:8788/v1/test/{machine}/{HOME}"),
        format!("ws://[::]:8788/v1/test/{machine}/{HOME}"),
        format!("ws://user@127.0.0.1:8788/v1/test/{machine}/{HOME}"),
        format!("ws://127.0.0.1:80/v1/test/{machine}/{HOME}"),
        format!("ws://[::ffff:127.0.0.1]:8788/v1/test/{machine}/{HOME}"),
        format!("ws://127.1:8788/v1/test/{machine}/{HOME}"),
        format!("http://127.0.0.1:8788/v1/test/{machine}/{HOME}"),
    ] {
        assert!(Relay::parse(&invalid).is_err(), "{invalid}");
    }
}

type Key = Arc<rustls::sign::CertifiedKey>;

fn two_keys() -> [Key; 2] {
    let temp = private_dir();
    ["one", "two"].map(|name| {
        let path = temp.path().canonicalize().unwrap().join(name);
        keys::generate(&path, false).unwrap();
        keys::load(&path).unwrap()
    })
}

fn fixture_bind() -> plakous::runner::protocol::Bind {
    plakous::runner::protocol::Bind {
        host_id: HOME.into(),
        host_instance: "00000000-0000-4000-8000-0000000000c1".into(),
        version: plakous::runner::protocol::VersionTriple::current("fixture", "test"),
        inspect: false,
    }
}

fn pin(key: &Key) -> Vec<u8> {
    key.cert[0].as_ref().to_vec()
}

#[test]
fn key_commands_print_only_public_keys_and_require_safe_explicit_replacement() {
    let directory = private_dir();
    let path = directory.path().canonicalize().unwrap().join("key");
    let mut generated = Vec::new();
    key_command(&path, Some(false), &mut generated).unwrap();
    let created = std::fs::read(&path).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    let mut shown = Vec::new();
    key_command(&path, None, &mut shown).unwrap();
    assert_eq!(generated, shown);
    assert_eq!(
        public_key(std::str::from_utf8(&shown).unwrap().trim()).unwrap(),
        pin(&keys::load(&path).unwrap())
    );
    assert!(keys::generate(&path, false).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), created);
    let symlink = path.with_extension("symlink");
    std::os::unix::fs::symlink(&path, &symlink).unwrap();
    assert!(keys::generate(&symlink, true).is_err());
    assert!(keys::public(&symlink).is_err());
    assert_ne!(
        keys::generate(&path, true).unwrap().as_bytes(),
        &shown[..shown.len() - 1]
    );
}

#[test]
fn uplink_channel_cap_accepts_only_whole_numbers_in_range() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    for (value, cap) in [("1", 1), ("96", 96), ("128", 128)] {
        assert_eq!(channel_cap(Some(OsStr::new(value))), cap, "{value}");
    }
    for value in [
        "0",
        "129",
        "-1",
        "",
        " 8",
        "8.0",
        "lots",
        "18446744073709551616",
    ] {
        assert_eq!(channel_cap(Some(OsStr::new(value))), 128, "{value:?}");
    }
    assert_eq!(channel_cap(Some(OsStr::from_bytes(b"\xff8"))), 128);
    assert_eq!(channel_cap(None), 128);
}

#[tokio::test]
async fn shared_daemon_entry_starts_only_when_the_socket_is_absent() {
    let dir = private_dir();
    let path = dir.path().join("s.sock");
    let (send, listener) = tokio::sync::oneshot::channel();
    let socket = path.clone();
    let start = move || {
        let server = tokio::net::UnixListener::bind(&socket)?;
        send.send(server).unwrap();
        Ok(())
    };
    let stream = crate::daemon::connect_or_start(&path, start, Duration::from_secs(1))
        .await
        .unwrap();
    let listening = listener.await.unwrap();
    let accepted = listening.accept().await.unwrap().0;
    let second = crate::daemon::connect_or_start(
        &path,
        || panic!("already running"),
        Duration::from_secs(1),
    )
    .await
    .unwrap();
    drop((stream, accepted, second));
}

#[tokio::test(start_paused = true)]
async fn mutual_pins_roles_machine_and_home_are_required() {
    let [host, runner] = two_keys();
    let correct = relay("fixture-machine", HOME);
    let different_machine = relay("different-machine", HOME);
    let different_home = relay("fixture-machine", "00000000-0000-4000-8000-000000000002");
    for (runner_role, runner_pin, host_pin, runner_relay, expected) in [
        (Role::Runner, pin(&host), pin(&runner), &correct, true),
        (Role::Runner, vec![0; 44], pin(&runner), &correct, false),
        (Role::Runner, pin(&host), vec![0; 44], &correct, false),
        (
            Role::Runner,
            pin(&host),
            pin(&runner),
            &different_machine,
            false,
        ),
        (
            Role::Runner,
            pin(&host),
            pin(&runner),
            &different_home,
            false,
        ),
        (Role::Host, pin(&host), pin(&runner), &correct, false),
    ] {
        let (a, b) = duplex(8192);
        let joined = tokio::time::timeout(Duration::from_millis(250), async {
            tokio::join!(
                carrier::authenticate(a, &correct, Role::Host, host.clone(), host_pin),
                carrier::authenticate(b, runner_relay, runner_role, runner.clone(), runner_pin),
            )
        })
        .await;
        assert_eq!(
            joined.is_ok_and(|(host, runner)| host.is_ok() && runner.is_ok()),
            expected
        );
    }
}

#[tokio::test(start_paused = true)]
async fn revocation_drops_an_idle_channel() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (mut host, runner) = duplex(8192);
    let admitted = Arc::new(AtomicBool::new(true));
    let live = admitted.clone();
    let monitor = tokio::spawn(async move {
        relay::revoked(tokio::time::interval(Duration::from_secs(1)), move || {
            live.load(Ordering::Relaxed)
        })
        .await;
        drop(runner);
    });
    host.write_all(b"authenticated channel").await.unwrap();
    admitted.store(false, Ordering::Relaxed);
    let mut bytes = [0; 16];
    assert_eq!(host.read(&mut bytes).await.unwrap(), 0);
    monitor.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn authenticated_bind_starts_on_demand_and_config_revocation_closes_the_link() {
    let directory = private_dir();
    let root = directory.path().canonicalize().unwrap();
    let home = RunnerHome::of(
        &root,
        &plakous::runner::protocol::VersionTriple::current("fixture", "test"),
    );
    std::fs::create_dir(home.root()).unwrap();
    let route = relay("fixture-machine", HOME);
    let [host_key, _] = two_keys();
    let host_pin = keys::encoded_public(&host_key).unwrap();
    let runner_key_file = root.join("key");
    let runner_pin = keys::generate(&runner_key_file, false).unwrap();
    let runner_key = keys::load(&runner_key_file).unwrap();
    std::fs::write(
        home.config_path(),
        format!(
            "hosts = [{HOME:?}]\n[edge]\nurl = {:?}\nkey_file = {:?}\ntoken_file = {:?}\n[edge.host_keys]\n{HOME:?} = {host_pin:?}\n",
            route.url.as_str(), runner_key_file, root.join("token")
        ),
    )
    .unwrap();
    // Keep the Unix socket short even under a long test temporary directory.
    let socket = root.join("s");
    let monitor = readings::Monitor::new();
    let served = Served {
        socket: &socket,
        monitor: &monitor,
    };
    let endpoint = endpoint(&home).unwrap();
    let guard = consent_guard(&home, &EdgeTarget::Singular, &endpoint, runner_pin);

    let (a, b) = duplex(8192);
    let qualifying_host = async {
        let mut stream =
            carrier::authenticate(a, &route, Role::Host, host_key.clone(), pin(&runner_key))
                .await
                .unwrap();
        stream.write_u8(Intent::Qualify as u8).await.unwrap();
        stream.flush().await.unwrap();
        assert!(stream.read_u8().await.is_err());
    };
    let ((), result) = tokio::join!(
        qualifying_host,
        serve_link(
            b,
            endpoint.clone(),
            served,
            "runner edge",
            runner_key.clone(),
            pin(&host_key),
            guard.clone(),
            || panic!("qualification must not start the daemon"),
        )
    );
    assert!(result.is_err());
    assert!(!socket.exists());

    let (a, b) = duplex(8192);
    let expected = frame::encode(&HostFrame::Bind(fixture_bind())).unwrap();
    let startup_frame = expected.clone();
    let path = socket.clone();
    let start = move || {
        let listener = tokio::net::UnixListener::bind(&path)?;
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(&[0, 0, 0, 1, 42]).await.unwrap();
            assert_eq!(read_first(&mut stream).await.unwrap(), startup_frame);
            stream.write_u8(17).await.unwrap();
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        });
        Ok(())
    };
    let exchange = async {
        let mut stream =
            carrier::authenticate(a, &route, Role::Host, host_key.clone(), pin(&runner_key))
                .await
                .unwrap();
        assert!(!socket.exists());
        stream.write_u8(Intent::Bind as u8).await.unwrap();
        stream.flush().await.unwrap();
        assert_eq!(read_first(&mut stream).await.unwrap(), [0, 0, 0, 1, 42]);
        stream.write_all(&expected).await.unwrap();
        stream.flush().await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 17);
        std::fs::write(home.config_path(), "hosts = []").unwrap();
        assert!(stream.read_u8().await.is_err());
    };
    let runner = async {
        tokio::select! {
            () = relay::revoked(tokio::time::interval(Duration::from_secs(1)), guard.clone()) => {}
            result = serve_link(
                b,
                endpoint,
                served,
                "runner edge",
                runner_key.clone(),
                pin(&host_key),
                guard,
                start,
            ) => {
                panic!("link ended before revocation: {result:?}");
            }
        }
    };
    tokio::join!(exchange, runner);
}

#[tokio::test]
async fn carrier_does_not_bypass_the_native_protocol_version() {
    use crate::fixture::{ClientWindows, Loopback};
    use plakous::runner::protocol::{Hello, VersionTriple};
    let [host, runner] = two_keys();
    let route = relay("fixture-machine", HOME);
    let (a, b) = duplex(8192);
    let (host_tls, runner_tls) = tokio::join!(
        carrier::authenticate(a, &route, Role::Host, host.clone(), pin(&runner)),
        carrier::authenticate(b, &route, Role::Runner, runner, pin(&host)),
    );
    let mut runner_tls = runner_tls.unwrap();
    let mut actual = VersionTriple::current("fixture", "test");
    actual.protocol += 1;
    let hello = RunnerFrame::Hello(Hello {
        version: actual.clone(),
        binary_id: None,
        runner_id: "fixture-runner".into(),
        instance: "fixture-instance".into(),
        boot_id: "fixture-boot".into(),
        machine_id: Some("fixture-machine".into()),
        descriptor: serde_json::Value::Null,
        capabilities: vec![],
        path: None,
        home: None,
        job_bound: 0,
    });
    runner_tls
        .write_all(&frame::encode(&hello).unwrap())
        .await
        .unwrap();
    runner_tls.flush().await.unwrap();
    let mut bind = fixture_bind();
    bind.version = VersionTriple::current("fixture", "test");
    let result = Loopback::connect(host_tls.unwrap(), bind, ClientWindows::default()).await;
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
    assert!(read_first(&mut runner_tls).await.is_err());
}

async fn next_tls_record(wire: &mut DuplexStream) -> Vec<u8> {
    let mut header = [0u8; 5];
    wire.read_exact(&mut header).await.unwrap();
    let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
    let mut record = vec![0; 5 + len];
    record[..5].copy_from_slice(&header);
    wire.read_exact(&mut record[5..]).await.unwrap();
    record
}

#[tokio::test]
async fn tamper_replay_and_reordering_are_terminal() {
    let [host, runner] = two_keys();
    let route = relay("fixture-machine", HOME);
    for attack in ["tamper", "replay", "reorder"] {
        let (a, mut into_host) = duplex(8192);
        let (b, mut from_runner) = duplex(8192);
        let (mut host_tls, mut runner_tls) = {
            let handshakes = async {
                tokio::join!(
                    carrier::authenticate(a, &route, Role::Host, host.clone(), pin(&runner)),
                    carrier::authenticate(b, &route, Role::Runner, runner.clone(), pin(&host)),
                )
            };
            tokio::select! {
                handshakes = handshakes => (handshakes.0.unwrap(), handshakes.1.unwrap()),
                _ = tokio::io::copy_bidirectional(&mut into_host, &mut from_runner) => panic!("handshake closed"),
                () = tokio::time::sleep(Duration::from_secs(2)) => panic!("handshake stalled"),
            }
        };
        runner_tls.write_all(b"first").await.unwrap();
        runner_tls.flush().await.unwrap();
        let mut first = next_tls_record(&mut from_runner).await;
        runner_tls.write_all(b"second").await.unwrap();
        runner_tls.flush().await.unwrap();
        let second = next_tls_record(&mut from_runner).await;
        match attack {
            "tamper" => {
                let byte = first.last_mut().unwrap();
                *byte ^= 1;
                into_host.write_all(&first).await.unwrap();
            }
            "replay" => {
                into_host.write_all(&first).await.unwrap();
                let mut body = [0; 5];
                host_tls.read_exact(&mut body).await.unwrap();
                assert_eq!(&body, b"first");
                into_host.write_all(&first).await.unwrap();
            }
            _ => into_host.write_all(&second).await.unwrap(),
        }
        let mut body = [0; 6];
        assert!(host_tls.read(&mut body).await.is_err());
    }
}

#[tokio::test]
async fn forwards_the_real_host_frame_only_for_the_authenticated_home_with_consent() {
    use plakous::runner::protocol::VersionTriple;
    let (mut peer, mut link) = duplex(8192);
    let (mut daemon, mut socket) = duplex(8192);
    for (host, admitted) in [(HOME, true), ("other", true), (HOME, false)] {
        let peer = &mut peer;
        let daemon = &mut daemon;
        let frame = HostFrame::Qualify {
            host_id: host.into(),
            version: VersionTriple::current("fixture", "test"),
        };
        let encoded = frame::encode(&frame).unwrap();
        let bridge = forward(&mut link, &mut socket, HOME, Intent::Qualify, || admitted);
        let exchange = async {
            daemon.write_all(&[0, 0, 0, 1, 42]).await.unwrap();
            assert_eq!(read_first(peer).await.unwrap(), [0, 0, 0, 1, 42]);
            let mut spontaneous = [0; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(10), daemon.read(&mut spontaneous))
                    .await
                    .is_err()
            );
            peer.write_all(&encoded).await.unwrap();
            assert_eq!(read_first(daemon).await.unwrap(), encoded);
        };
        tokio::select! {
            result = bridge => assert!(result.is_err() && !(admitted && host == HOME)),
            () = exchange => assert!(admitted && host == HOME),
        }
    }
}

#[tokio::test]
async fn reconnect_preserves_and_reconciles_a_promoted_daemon_job() {
    use crate::fixture::{ClientWindows, Loopback};
    use crate::{RunnerIdentity, RunnerService};
    use plakous::runner::protocol::VersionTriple;
    use plakous::tools::runner::RunnerSessions;
    use plakous::tools::{
        ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, JobStatus,
        JobStopReason, JoinedProcessCommand, JoinedProcessStartRequest, JoinedProcessTerminalMode,
        LineOwner, OperationClass, OperationContext, RunnerId,
    };
    let root = private_dir();
    let scope = ExecutionEnvironmentScope::Run(HOME.parse().unwrap());
    let environment = ExecutionEnvironment::host(
        scope,
        root.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )
    .unwrap();
    let version = VersionTriple::current("fixture", "test");
    let service = RunnerService::new(
        environment.clone(),
        RunnerIdentity {
            runner_id: RunnerId::new("edge-fixture").unwrap(),
            version: version.clone(),
            boot_id: "fixture-boot".into(),
            binary_id: None,
        },
    )
    .unwrap();
    let [host, runner] = two_keys();
    let route = relay("fixture-machine", HOME);
    let connect = || async {
        let (a, b) = duplex(64 * 1024);
        let (host_tls, runner_tls) = tokio::join!(
            carrier::authenticate(a, &route, Role::Host, host.clone(), pin(&runner)),
            carrier::authenticate(b, &route, Role::Runner, runner.clone(), pin(&host)),
        );
        let mut runner_tls = runner_tls.unwrap();
        let (mut bridge, daemon) = duplex(64 * 1024);
        let service = service.clone();
        let serve = tokio::spawn(async move { service.serve_connection(daemon).await });
        let uplink = tokio::spawn(async move {
            let _ = forward(&mut runner_tls, &mut bridge, HOME, Intent::Bind, || true).await;
        });
        (host_tls.unwrap(), uplink, serve)
    };
    let (stream, uplink, serve) = connect().await;
    let mut bind = fixture_bind();
    bind.version = version;
    let (client, hello) = Loopback::connect(stream, bind.clone(), ClientWindows::default())
        .await
        .unwrap();
    let owner = LineOwner::new(
        "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
        1,
        "00000000-0000-0000-0000-0000000000b1".parse().unwrap(),
        1,
    );
    let sessions = RunnerSessions::from_link(client.backend().link(), &environment, owner);
    let operation = OperationContext::new(plakous::model::CancellationToken::new()).with_class(
        OperationClass::EffectCall {
            call_id: "00000000-0000-0000-0000-000000000002".parse().unwrap(),
            attempt_id: "00000000-0000-0000-0000-000000000003".parse().unwrap(),
        },
    );
    let start = JoinedProcessStartRequest::new(
        JoinedProcessCommand::literal(
            std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|directory| directory.join("cat"))
                .find(|candidate| candidate.is_file())
                .unwrap(),
            Vec::<String>::new(),
        )
        .unwrap(),
        ".",
        Vec::new(),
        true,
        JoinedProcessTerminalMode::Pipes,
    )
    .unwrap();
    let job = sessions.start(start, operation).await.unwrap();
    sessions.promote(job).await.unwrap();
    let before = sessions.jobs().await.unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].status, JobStatus::Running);
    uplink.abort();
    assert!(uplink.await.unwrap_err().is_cancelled());
    serve.await.unwrap();
    let (stream, uplink, serve) = connect().await;
    let (client, resumed) = Loopback::connect(stream, bind, ClientWindows::default())
        .await
        .unwrap();
    assert_eq!(resumed.instance, hello.instance);
    let sessions = RunnerSessions::from_link(client.backend().link(), &environment, owner);
    let after = sessions.jobs().await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].session_id, before[0].session_id);
    assert_eq!(after[0].number, before[0].number);
    assert_eq!(after[0].status, JobStatus::Running);
    sessions
        .stop_jobs(JobStopReason::User, Duration::ZERO)
        .await
        .unwrap();
    uplink.abort();
    let _ = uplink.await;
    serve.await.unwrap();
}

#[test]
fn onboarding_keeps_roots_settings_and_other_consents() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();
    let machine = Machine {
        home: root.clone(),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let home = machine.runner_home();
    let id = home.runner_id().unwrap();
    let other = "00000000-0000-4000-8000-000000000002";
    std::fs::write(
        home.config_path(),
        format!("# keep\nroots = ['/one']\nidle_exit_seconds = 42\nhosts = ['{other}']\n"),
    )
    .unwrap();
    let token = root.join("token");
    std::fs::write(&token, "offline-fixture").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut args = InitEdge {
        home_id: HOME.into(),
        host_key: keys::generate(&root.join("host.key"), false).unwrap(),
        url: format!("ws://127.0.0.1:8788/v1/test/{{fingerprint}}/{HOME}"),
        token_file: token,
        key_file: Some(home.root().join("private.key")),
        roots: vec!["/one".into(), "/two".into()],
        edge_name: None,
        runner_name: Some("worker".into()),
        force: false,
        replace_key: false,
    };
    let machine_id = "11111111222233334444555555555555";
    let fp = fingerprint(machine_id);
    let init = |args: &InitEdge| onboarding::init_edge_for(&machine, args, &fp);
    let report = init(&args).unwrap();
    let identity = onboarding::identity_for(&machine, None, &fp).unwrap();
    assert_eq!(identity["fingerprint"], fp);
    assert_eq!(identity["runner_id"], id);
    assert_eq!(identity["runner_key"], report["runner_key"]);
    let endpoint = endpoint(&home).unwrap();
    assert!(endpoint.relay.matches_machine(machine_id));
    assert_eq!(endpoint.peer, args.host_key);
    args.force = true;
    args.url = args.url.replace("127.0.0.1", "[::1]");
    assert_eq!(init(&args).unwrap()["runner_key"], report["runner_key"]);
    let config = home.config().unwrap();
    assert_eq!(config.roots, [PathBuf::from("/one"), PathBuf::from("/two")]);
    assert_eq!(config.hosts, [other, HOME]);
    assert_eq!(config.idle_exit_seconds, Some(42));
    let before = std::fs::read_to_string(home.config_path()).unwrap();
    assert!(before.contains("# keep"));
    assert!(!before.contains("offline-fixture"));
    args.url = args.url.replace(HOME, other);
    assert!(init(&args).is_err());
    assert_eq!(std::fs::read_to_string(home.config_path()).unwrap(), before);
}

#[test]
fn bootstrap_never_creates_directories_through_a_link() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();
    let machine = Machine {
        home: root.clone(),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let token = root.join("token");
    std::fs::write(&token, "offline-fixture").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let args = InitEdge {
        home_id: HOME.into(),
        host_key: keys::generate(&root.join("host.key"), false).unwrap(),
        url: format!("wss://relay.invalid/v1/test/{{fingerprint}}/{HOME}"),
        token_file: token,
        key_file: Some(root.join("link/missing/private.key")),
        roots: vec![],
        edge_name: None,
        runner_name: Some("worker".into()),
        force: false,
        replace_key: true,
    };
    assert!(onboarding::init_edge_for(&machine, &args, &fingerprint("fixture")).is_err());
    assert_eq!(outside.read_dir().unwrap().count(), 0);
    assert!(!machine.runner_home().root().exists());
}

fn short_private_dir() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = if temp.path().canonicalize().unwrap().as_os_str().len() > 45 {
        drop(temp);
        tempfile::Builder::new()
            .prefix("p")
            .tempdir_in("/tmp")
            .unwrap()
    } else {
        temp
    };
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn per_edge_locks_isolate_named_edges_and_block_races_with_all() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();

    // Singular edge uses edge.lock; named edges use edge-<name>.lock.
    let alpha = EdgeTarget::Named("alpha".into());
    let beta = EdgeTarget::Named("beta".into());
    let lock_a = lock_uplink_target(&root, &alpha).unwrap();
    assert!(root.join("edge-alpha.lock").exists());
    assert!(is_uplink_locked(&root, &alpha));
    assert!(!is_uplink_locked(&root, &beta));

    // Distinct named edges do not block each other.
    let lock_b = lock_uplink_target(&root, &beta).unwrap();
    assert!(root.join("edge-beta.lock").exists());
    assert!(is_uplink_locked(&root, &beta));

    // Re-locking an already-locked named edge fails cleanly.
    let err = lock_uplink_target(&root, &alpha).unwrap_err();
    assert!(err.message().contains("alpha"), "{err}");
    assert!(err.message().contains("already running"), "{err}");

    drop(lock_a);
    assert!(!is_uplink_locked(&root, &alpha));
    assert!(is_uplink_locked(&root, &beta));
    drop(lock_b);
    assert!(!is_uplink_locked(&root, &beta));
}

#[test]
fn named_onboarding_refuses_clobbering_singular_and_rejects_duplicates() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();
    let machine = Machine {
        home: root.clone(),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let home = machine.runner_home();
    let fp = fingerprint("multi-edge-machine");
    let h1 = "00000000-0000-4000-8000-000000000011";
    let h2 = "00000000-0000-4000-8000-000000000012";
    let k1 = keys::generate(&root.join("h1.key"), false).unwrap();
    let k2 = keys::generate(&root.join("h2.key"), false).unwrap();
    let tok1 = root.join("tok1");
    let tok2 = root.join("tok2");
    for (p, v) in [(&tok1, "token-one\n"), (&tok2, "token-two\n")] {
        std::fs::write(p, v).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let init = |args: &InitEdge| onboarding::init_edge_for(&machine, args, &fp);
    let r1 = init(&InitEdge {
        home_id: h1.into(),
        host_key: k1.clone(),
        url: format!("wss://relay-a.invalid/v1/prod/{{fingerprint}}/{h1}"),
        token_file: tok1.clone(),
        key_file: None,
        roots: vec!["/work".into()],
        edge_name: Some("prod".into()),
        runner_name: Some("build-box".into()),
        force: false,
        replace_key: false,
    })
    .unwrap();
    assert_eq!(r1["edge"], "prod");
    assert!(
        r1["pair_command"]
            .as_str()
            .unwrap()
            .starts_with("plak-host runner pair build-box ")
    );

    // Omitting --name when [edges] exists fails closed without touching runner.toml.
    let before = std::fs::read_to_string(home.config_path()).unwrap();
    let err = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2.clone(),
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok2.clone(),
        key_file: None,
        roots: vec![],
        edge_name: None,
        runner_name: None,
        force: true,
        replace_key: false,
    })
    .unwrap_err();
    assert!(err.message().contains("--name"), "{err}");
    assert_eq!(std::fs::read_to_string(home.config_path()).unwrap(), before);

    // Duplicate host_key or relay_url across named edges fails closed atomically.
    let dup_key_err = init(&InitEdge {
        home_id: h2.into(),
        host_key: k1.clone(),
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok2.clone(),
        key_file: None,
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap_err();
    assert!(
        dup_key_err.message().contains("duplicate edge host_key"),
        "{dup_key_err}"
    );
    assert_eq!(std::fs::read_to_string(home.config_path()).unwrap(), before);

    // Valid second named edge succeeds without --force and gets its own isolated default key.
    let r2 = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2.clone(),
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok2.clone(),
        key_file: None,
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap();
    assert_eq!(r2["edge"], "staging");
    assert_ne!(r2["runner_key"], r1["runner_key"]);
    assert!(root.join("edge/prod.key").exists());
    assert!(root.join("edge/staging.key").exists());
    assert!(!root.join("edge/runner.key").exists());

    // Identity reports both edges with their distinct keys and null top-level runner_key,
    // without printing secrets.
    let id = onboarding::identity_for(&machine, None, &fp).unwrap();
    assert!(id["runner_key"].is_null());
    let edges = id["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2);
    assert_eq!(edges[0]["name"], "prod");
    assert_eq!(edges[0]["relay_host"], "relay-a.invalid");
    assert_eq!(edges[0]["runner_key"], r1["runner_key"]);
    assert_eq!(edges[1]["name"], "staging");
    assert_eq!(edges[1]["relay_host"], "relay-b.invalid");
    assert_eq!(edges[1]["runner_key"], r2["runner_key"]);
    let rendered = id.to_string();
    assert!(!rendered.contains("token-one"));
    assert!(!rendered.contains("token-two"));

    // Singular [edge] refuses adding --name cleanly.
    let singular_dir = private_dir();
    let sroot = singular_dir.path().canonicalize().unwrap();
    let smachine = Machine {
        home: sroot.clone(),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let stok = sroot.join("tok");
    std::fs::write(&stok, "singular-token\n").unwrap();
    std::fs::set_permissions(&stok, std::fs::Permissions::from_mode(0o600)).unwrap();
    onboarding::init_edge_for(
        &smachine,
        &InitEdge {
            home_id: h1.into(),
            host_key: k1.clone(),
            url: format!("wss://relay-a.invalid/v1/prod/{{fingerprint}}/{h1}"),
            token_file: stok.clone(),
            key_file: None,
            roots: vec!["/work".into()],
            edge_name: None,
            runner_name: None,
            force: false,
            replace_key: false,
        },
        &fp,
    )
    .unwrap();
    let sbefore = std::fs::read_to_string(smachine.runner_home().config_path()).unwrap();
    let conflict = onboarding::init_edge_for(
        &smachine,
        &InitEdge {
            home_id: h2.into(),
            host_key: k2,
            url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
            token_file: stok,
            key_file: None,
            roots: vec![],
            edge_name: Some("staging".into()),
            runner_name: None,
            force: true,
            replace_key: false,
        },
        &fp,
    )
    .unwrap_err();
    assert!(conflict.message().contains("singular [edge]"), "{conflict}");
    assert_eq!(
        std::fs::read_to_string(smachine.runner_home().config_path()).unwrap(),
        sbefore
    );
}

#[test]
fn replace_key_refuses_shared_key_file_or_inode_across_edges() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();
    let machine = Machine {
        home: root.clone(),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let home = machine.runner_home();
    let fp = fingerprint("shared-key-guard-machine");
    let h1 = "00000000-0000-4000-8000-000000000021";
    let h2 = "00000000-0000-4000-8000-000000000022";
    let h3 = "00000000-0000-4000-8000-000000000023";
    let k1 = keys::generate(&root.join("h1.key"), false).unwrap();
    let k2 = keys::generate(&root.join("h2.key"), false).unwrap();
    let k3 = keys::generate(&root.join("h3.key"), false).unwrap();
    let tok = root.join("tok");
    std::fs::write(&tok, "shared-guard-token\n").unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();

    let shared_key = root.join("edge/shared.key");
    let init = |args: &InitEdge| onboarding::init_edge_for(&machine, args, &fp);

    let r1 = init(&InitEdge {
        home_id: h1.into(),
        host_key: k1,
        url: format!("wss://relay-a.invalid/v1/prod/{{fingerprint}}/{h1}"),
        token_file: tok.clone(),
        key_file: Some(shared_key.clone()),
        roots: vec!["/work".into()],
        edge_name: Some("prod".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap();
    let shared_bytes = std::fs::read(&shared_key).unwrap();

    // Sharing an explicit --key-file without --replace-key is allowed.
    let r2 = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2.clone(),
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok.clone(),
        key_file: Some(shared_key.clone()),
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap();
    assert_eq!(r2["runner_key"], r1["runner_key"]);
    let config_before = std::fs::read_to_string(home.config_path()).unwrap();

    // --replace-key with --force on a shared key file is refused without modifying key or config.
    let err_same_path = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2,
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok.clone(),
        key_file: Some(shared_key.clone()),
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: true,
        replace_key: true,
    })
    .unwrap_err();
    assert!(
        err_same_path
            .message()
            .contains("shared with another configured edge"),
        "{err_same_path}"
    );
    assert_eq!(std::fs::read(&shared_key).unwrap(), shared_bytes);
    assert_eq!(
        std::fs::read_to_string(home.config_path()).unwrap(),
        config_before
    );

    // --replace-key when adding a new edge pointing to the same key file is also refused.
    let err_new_edge = init(&InitEdge {
        home_id: h3.into(),
        host_key: k3.clone(),
        url: format!("wss://relay-c.invalid/v1/canary/{{fingerprint}}/{h3}"),
        token_file: tok.clone(),
        key_file: Some(shared_key.clone()),
        roots: vec![],
        edge_name: Some("canary".into()),
        runner_name: None,
        force: false,
        replace_key: true,
    })
    .unwrap_err();
    assert!(
        err_new_edge
            .message()
            .contains("shared with another configured edge"),
        "{err_new_edge}"
    );
    assert_eq!(std::fs::read(&shared_key).unwrap(), shared_bytes);

    // --replace-key through a hardlink inode alias of another edge's key is also refused.
    let alias_key = root.join("edge/alias.key");
    std::fs::hard_link(&shared_key, &alias_key).unwrap();
    let err_alias = init(&InitEdge {
        home_id: h3.into(),
        host_key: k3.clone(),
        url: format!("wss://relay-c.invalid/v1/canary/{{fingerprint}}/{h3}"),
        token_file: tok.clone(),
        key_file: Some(alias_key.clone()),
        roots: vec![],
        edge_name: Some("canary".into()),
        runner_name: None,
        force: false,
        replace_key: true,
    })
    .unwrap_err();
    assert!(
        err_alias
            .message()
            .contains("shared with another configured edge"),
        "{err_alias}"
    );
    std::fs::remove_file(&alias_key).unwrap();
    assert_eq!(std::fs::read(&shared_key).unwrap(), shared_bytes);

    // An edge with its own unshared key (edge/canary.key) CAN rotate with --replace-key.
    let r3 = init(&InitEdge {
        home_id: h3.into(),
        host_key: k3.clone(),
        url: format!("wss://relay-c.invalid/v1/canary/{{fingerprint}}/{h3}"),
        token_file: tok.clone(),
        key_file: None,
        roots: vec![],
        edge_name: Some("canary".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap();
    let r3_rotated = init(&InitEdge {
        home_id: h3.into(),
        host_key: k3,
        url: format!("wss://relay-c.invalid/v1/canary/{{fingerprint}}/{h3}"),
        token_file: tok,
        key_file: None,
        roots: vec![],
        edge_name: Some("canary".into()),
        runner_name: None,
        force: true,
        replace_key: true,
    })
    .unwrap();
    assert_ne!(r3_rotated["runner_key"], r3["runner_key"]);
    assert_eq!(std::fs::read(&shared_key).unwrap(), shared_bytes);
}

#[test]
fn init_edge_refuses_colliding_key_and_token_files_across_edges() {
    let temp = private_dir();
    let root = temp.path().canonicalize().unwrap();
    let machine = Machine {
        home: root.clone(),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let home = machine.runner_home();
    let fp = fingerprint("cross-role-file-guard");
    let h1 = "00000000-0000-4000-8000-000000000031";
    let h2 = "00000000-0000-4000-8000-000000000032";
    let k1 = keys::generate(&root.join("h1.key"), false).unwrap();
    let k2 = keys::generate(&root.join("h2.key"), false).unwrap();
    let tok_a = root.join("tok-a");
    let tok_b = root.join("tok-b");
    std::fs::write(&tok_a, "live-prod-token\n").unwrap();
    std::fs::write(&tok_b, "live-staging-token\n").unwrap();
    std::fs::set_permissions(&tok_a, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&tok_b, std::fs::Permissions::from_mode(0o600)).unwrap();

    let init = |args: &InitEdge| onboarding::init_edge_for(&machine, args, &fp);
    init(&InitEdge {
        home_id: h1.into(),
        host_key: k1,
        url: format!("wss://relay-a.invalid/v1/prod/{{fingerprint}}/{h1}"),
        token_file: tok_a.clone(),
        key_file: None,
        roots: vec!["/work".into()],
        edge_name: Some("prod".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap();
    let config_before = std::fs::read_to_string(home.config_path()).unwrap();
    let tok_a_bytes = std::fs::read(&tok_a).unwrap();

    // Targeting another edge's token_file as --key-file (both with and without --replace-key)
    // is refused without touching the token file or runner.toml.
    for replace_key in [false, true] {
        let err = init(&InitEdge {
            home_id: h2.into(),
            host_key: k2.clone(),
            url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
            token_file: tok_b.clone(),
            key_file: Some(tok_a.clone()),
            roots: vec![],
            edge_name: Some("staging".into()),
            runner_name: None,
            force: false,
            replace_key,
        })
        .unwrap_err();
        assert!(
            err.message()
                .contains("key file must be distinct from other edges' token files"),
            "replace_key={replace_key}: {err}"
        );
        assert_eq!(std::fs::read(&tok_a).unwrap(), tok_a_bytes);
        assert_eq!(
            std::fs::read_to_string(home.config_path()).unwrap(),
            config_before
        );
    }

    // Hardlink inode alias to another edge's token_file as --key-file is also refused.
    let tok_alias = root.join("tok-a-alias");
    std::fs::hard_link(&tok_a, &tok_alias).unwrap();
    let alias_err = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2.clone(),
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok_b,
        key_file: Some(tok_alias.clone()),
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: false,
        replace_key: true,
    })
    .unwrap_err();
    std::fs::remove_file(&tok_alias).unwrap();
    assert!(
        alias_err
            .message()
            .contains("key file must be distinct from other edges' token files"),
        "{alias_err}"
    );
    assert_eq!(std::fs::read(&tok_a).unwrap(), tok_a_bytes);
    assert_eq!(
        std::fs::read_to_string(home.config_path()).unwrap(),
        config_before
    );

    // Default key collision: another edge whose token_file lives at edge/staging.key
    // refuses `init-edge --name staging` without overwriting that token!
    let decoy_token = root.join("edge/staging.key");
    std::fs::write(&decoy_token, "decoy-token-at-default-key\n").unwrap();
    std::fs::set_permissions(&decoy_token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let h3 = "00000000-0000-4000-8000-000000000033";
    let k3 = keys::generate(&root.join("h3.key"), false).unwrap();
    init(&InitEdge {
        home_id: h3.into(),
        host_key: k3,
        url: format!("wss://relay-c.invalid/v1/canary/{{fingerprint}}/{h3}"),
        token_file: decoy_token.clone(),
        key_file: None,
        roots: vec![],
        edge_name: Some("canary".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap();
    let decoy_bytes = std::fs::read(&decoy_token).unwrap();
    let default_collision = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2.clone(),
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: tok_a,
        key_file: None,
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: false,
        replace_key: true,
    })
    .unwrap_err();
    assert!(
        default_collision
            .message()
            .contains("key file must be distinct from other edges' token files"),
        "{default_collision}"
    );
    assert_eq!(std::fs::read(&decoy_token).unwrap(), decoy_bytes);

    // Reverse cross-role collision: passing another edge's key_file as --token-file is also refused.
    let reverse_token = root.join("edge/reverse-key-slot");
    std::fs::write(&reverse_token, "reverse-token-payload\n").unwrap();
    std::fs::set_permissions(&reverse_token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut raw = std::fs::read_to_string(home.config_path()).unwrap();
    raw = raw.replace(
        root.join("edge/canary.key").to_str().unwrap(),
        reverse_token.to_str().unwrap(),
    );
    std::fs::write(home.config_path(), &raw).unwrap();
    let rev_err = init(&InitEdge {
        home_id: h2.into(),
        host_key: k2,
        url: format!("wss://relay-b.invalid/v1/staging/{{fingerprint}}/{h2}"),
        token_file: reverse_token,
        key_file: Some(root.join("edge/staging-unique.key")),
        roots: vec![],
        edge_name: Some("staging".into()),
        runner_name: None,
        force: false,
        replace_key: false,
    })
    .unwrap_err();
    assert!(
        rev_err
            .message()
            .contains("token file must be distinct from other edges' key files"),
        "{rev_err}"
    );
}

#[tokio::test]
async fn supervisor_cancels_monitor_and_errors_when_all_edges_terminate_without_shutdown() {
    // 1. All edge tasks panic/terminate without shutdown -> cancels monitor and returns Err.
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async {
        panic!("simulated edge task crash");
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        supervise_tasks(tasks, shutdown_rx, std::future::pending()),
    )
    .await
    .expect("supervisor hung on monitor_task after all edge tasks exited");
    let err = result.unwrap_err();
    assert!(err.message().contains("terminated unexpectedly"), "{err}");

    // 2. Clean shutdown returns Ok(()).
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    let mut task_shutdown = shutdown_rx.clone();
    tasks.spawn(async move {
        wait_shutdown(&mut task_shutdown).await;
    });
    let _ = shutdown_tx.send(true);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        supervise_tasks(tasks, shutdown_rx, std::future::pending()),
    )
    .await
    .expect("supervisor did not exit on clean shutdown");
    assert!(result.is_ok(), "{result:?}");
}

/// Local mock loopback WebSocket relay for deterministic multi-edge tests.
struct MockRelay {
    url: String,
    relay: Relay,
    incoming: tokio::sync::mpsc::Receiver<DuplexStream>,
    status_override: Arc<std::sync::atomic::AtomicU16>,
    disconnect: tokio::sync::watch::Sender<u64>,
    seen_auth: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockRelay {
    async fn start(deployment: &str, fp: &str, home_id: &str, expected_token: &str) -> Self {
        use futures_util::{SinkExt as _, StreamExt as _};
        use std::sync::atomic::{AtomicU16, Ordering};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
        use tokio_tungstenite::tungstenite::http::StatusCode;
        use tokio_tungstenite::tungstenite::protocol::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("ws://127.0.0.1:{port}/v1/{deployment}/{fp}/{home_id}");
        let relay = Relay::parse(&url).unwrap();
        let (tx, incoming) = tokio::sync::mpsc::channel(16);
        let status_override = Arc::new(AtomicU16::new(0));
        let (disconnect, disconnect_rx) = tokio::sync::watch::channel(0u64);
        let seen_auth = Arc::new(std::sync::Mutex::new(Vec::new()));
        let expected_auth = format!("Bearer {expected_token}");

        let status_clone = Arc::clone(&status_override);
        let seen_clone = Arc::clone(&seen_auth);
        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let status = status_clone.load(Ordering::SeqCst);
                let expected = expected_auth.clone();
                let seen = Arc::clone(&seen_clone);
                let tx = tx.clone();
                let mut drop_rx = disconnect_rx.clone();
                tokio::spawn(async move {
                    #[allow(
                        clippy::result_large_err,
                        reason = "tungstenite accept_hdr_async fixes Err = ErrorResponse"
                    )]
                    let callback =
                        |req: &Request,
                         response: Response|
                         -> std::result::Result<Response, ErrorResponse> {
                            let auth = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_owned);
                            seen.lock().unwrap().push(auth.clone());
                            if status != 0 {
                                let code = StatusCode::from_u16(status)
                                    .unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
                                return Err(Response::builder().status(code).body(None).unwrap());
                            }
                            if auth.as_deref() != Some(expected.as_str()) {
                                return Err(Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .body(None)
                                    .unwrap());
                            }
                            Ok(response)
                        };
                    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, callback).await
                    else {
                        return;
                    };
                    if ws.send(Message::Text(policy::READY.into())).await.is_err() {
                        return;
                    }
                    let (host_local, host_wire) = duplex(64 * 1024);
                    if tx.send(host_local).await.is_err() {
                        return;
                    }
                    let (mut sink, mut source) = ws.split();
                    let (mut from_host, mut to_host) = tokio::io::split(host_wire);
                    let mut buf = vec![0u8; 8192];
                    let initial_gen = *drop_rx.borrow();
                    loop {
                        let dropped = async {
                            let _ = drop_rx.wait_for(|g| *g != initial_gen).await;
                        };
                        tokio::select! {
                            () = dropped => {
                                let _ = sink.send(Message::Close(None)).await;
                                break;
                            }
                            msg = source.next() => match msg {
                                Some(Ok(Message::Binary(bytes))) => {
                                    if to_host.write_all(&bytes).await.is_err() {
                                        break;
                                    }
                                    if sink.send(Message::Text(policy::CREDIT.into())).await.is_err() {
                                        break;
                                    }
                                }
                                Some(Ok(Message::Text(text))) if text == "edge-probe-v1" => {
                                    let _ = sink.send(Message::Text(policy::IDLE.into())).await;
                                }
                                Some(Ok(Message::Text(text))) if text.starts_with(policy::READ) => {}
                                Some(Ok(Message::Close(_))) | None => break,
                                _ => {}
                            },
                            read = from_host.read(&mut buf) => match read {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let receipt = uuid::Uuid::new_v4();
                                    let mut payload = format!("{receipt}").into_bytes();
                                    payload.extend_from_slice(&buf[..n]);
                                    if sink.send(Message::Binary(payload.into())).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });

        Self {
            url,
            relay,
            incoming,
            status_override,
            disconnect,
            seen_auth,
            task,
        }
    }

    async fn accept_wire(&mut self) -> DuplexStream {
        tokio::time::timeout(Duration::from_secs(5), self.incoming.recv())
            .await
            .expect("timed out waiting for runner edge leg")
            .expect("mock relay channel closed")
    }

    fn set_status(&self, code: u16) {
        self.status_override
            .store(code, std::sync::atomic::Ordering::SeqCst);
    }

    fn drop_active(&self) {
        self.disconnect.send_modify(|generation| *generation += 1);
    }

    fn seen_auth_headers(&self) -> Vec<Option<String>> {
        self.seen_auth.lock().unwrap().clone()
    }
}

impl Drop for MockRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_shared_test_daemon(
    machine: &Machine,
    workspace: &Path,
) -> (tokio::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    let home = machine.runner_home();
    let socket = checked_socket(&home).unwrap();
    let build = home.prepare_build().unwrap();
    let run = crate::daemon::private_directory_at(&build, Path::new("run")).unwrap();
    let floors = crate::floors::FileOwnerFloors::open_at(build, home.floors_path()).unwrap();
    let scope = plakous::tools::ExecutionEnvironmentScope::Run(
        "00000000-0000-4000-8000-0000000000aa".parse().unwrap(),
    );
    let environment = crate::machine::initial_environment(scope, workspace).unwrap();
    let runner_id = home.runner_id().unwrap();
    let service = crate::service::RunnerService::start(
        environment,
        crate::service::RunnerIdentity {
            runner_id: plakous::tools::RunnerId::new(runner_id).unwrap(),
            version: machine.version.clone(),
            boot_id: "test-boot".into(),
            binary_id: None,
        },
        crate::service::Policy::Machine {
            home: home.clone(),
            scope,
            roots: vec![workspace.to_path_buf()],
            protected: vec![machine.home.clone()],
            local_host: crate::home::host_id(&machine.home).unwrap(),
        },
        None,
        None,
        None,
        crate::state::Tables::with_floors(Arc::new(floors)),
    )
    .unwrap();
    let (stop_tx, stop_rx) = tokio::sync::mpsc::channel(2);
    let handle = tokio::spawn(async move {
        let _ = crate::daemon::serve_socket_at(
            service,
            run,
            &socket,
            Duration::from_secs(300),
            stop_rx,
        )
        .await;
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !checked_socket(&machine.runner_home()).unwrap().exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "shared test daemon did not bind socket"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (stop_tx, handle)
}

async fn run_echo_over_client(
    client: &crate::fixture::Loopback,
    workspace: &Path,
    marker: &str,
    owner_seed: u8,
) -> String {
    use plakous::tools::runner::RunnerSessions;
    use plakous::tools::{
        ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
        JoinedProcessCommand, JoinedProcessStartRequest, JoinedProcessTerminalMode, LineOwner,
        OperationClass, OperationContext,
    };
    use plakous_tools::JoinedProcessOutputCursor;
    let scope = ExecutionEnvironmentScope::Run(
        format!("00000000-0000-4000-8000-0000000000{owner_seed:02x}")
            .parse()
            .unwrap(),
    );
    let environment =
        ExecutionEnvironment::host(scope, workspace, ".", ExecutionEnvironmentConfig::default())
            .unwrap();
    let owner = LineOwner::new(
        format!("00000000-0000-4000-8000-0000000001{owner_seed:02x}")
            .parse()
            .unwrap(),
        1,
        format!("00000000-0000-4000-8000-0000000002{owner_seed:02x}")
            .parse()
            .unwrap(),
        1,
    );
    let sessions = RunnerSessions::from_link(client.backend().link(), &environment, owner);
    let sh = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("sh"))
        .find(|candidate| candidate.is_file())
        .unwrap();
    let request = JoinedProcessStartRequest::new(
        JoinedProcessCommand::literal(sh, ["-c".to_owned(), format!("printf %s '{marker}'")])
            .unwrap(),
        ".",
        Vec::new(),
        false,
        JoinedProcessTerminalMode::Pipes,
    )
    .unwrap();
    let operation = OperationContext::new(plakous::model::CancellationToken::new()).with_class(
        OperationClass::EffectCall {
            call_id: uuid::Uuid::new_v4().to_string().parse().unwrap(),
            attempt_id: uuid::Uuid::new_v4().to_string().parse().unwrap(),
        },
    );
    let id = sessions.start(request, operation).await.unwrap();
    let mut output = Vec::new();
    let mut cursor = JoinedProcessOutputCursor::new(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let polled = sessions
            .poll_from(
                id,
                cursor,
                1 << 16,
                64,
                Duration::from_secs(1),
                OperationContext::new(plakous::model::CancellationToken::new()),
            )
            .await
            .unwrap();
        for record in polled.records() {
            output.extend_from_slice(record.bytes());
        }
        cursor = polled.next_cursor();
        if polled.status().is_terminal() && polled.records().is_empty() {
            return String::from_utf8(output).unwrap();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "command over edge client did not finish"
        );
    }
}

/// Two simultaneous local relays served by ONE multi-edge supervisor share ONE
/// `runner-id` and ONE local daemon, execute concurrent commands independently,
/// enforce per-edge auth/pin/home isolation, and shut down cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_edge_supervisor_shares_one_runner_id_and_daemon_with_strict_isolation() {
    use crate::fixture::{ClientWindows, Loopback};

    let temp = short_private_dir();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("work");
    std::fs::create_dir(&workspace).unwrap();
    let secrets = root.join("edge");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();

    let machine = Machine {
        home: root.join("plak"),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let home = machine.runner_home();
    std::fs::create_dir_all(home.root()).unwrap();
    std::fs::set_permissions(home.root(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let expected_runner_id = home.runner_id().unwrap();

    let machine_id = "22222222333344445555666677778888";
    let fp = fingerprint(machine_id);
    let home_a = "00000000-0000-4000-8000-0000000000a1";
    let home_b = "00000000-0000-4000-8000-0000000000b2";

    let alpha_key_path = secrets.join("host-a.key");
    let beta_key_path = secrets.join("host-b.key");
    let runner_key_path = secrets.join("runner.key");
    let alpha_pub = keys::generate(&alpha_key_path, false).unwrap();
    let beta_pub = keys::generate(&beta_key_path, false).unwrap();
    let _runner_pub = keys::generate(&runner_key_path, false).unwrap();
    let alpha_key = keys::load(&alpha_key_path).unwrap();
    let beta_key = keys::load(&beta_key_path).unwrap();
    let runner_key = keys::load(&runner_key_path).unwrap();

    let tok_a = secrets.join("a.token");
    let tok_b = secrets.join("b.token");
    std::fs::write(&tok_a, "secret-token-alpha\n").unwrap();
    std::fs::write(&tok_b, "secret-token-beta\n").unwrap();
    std::fs::set_permissions(&tok_a, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&tok_b, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut relay_a = MockRelay::start("prod", &fp, home_a, "secret-token-alpha").await;
    let mut relay_b = MockRelay::start("staging", &fp, home_b, "secret-token-beta").await;

    std::fs::write(
        home.config_path(),
        format!(
            "roots = [{:?}]\nhosts = [{home_a:?}, {home_b:?}]\n\
             [edges.alpha]\nurl = {:?}\nkey_file = {:?}\ntoken_file = {:?}\n[edges.alpha.host_keys]\n{home_a:?} = {alpha_pub:?}\n\
             [edges.beta]\nurl = {:?}\nkey_file = {:?}\ntoken_file = {:?}\n[edges.beta.host_keys]\n{home_b:?} = {beta_pub:?}\n",
            workspace, relay_a.url, runner_key_path, tok_a, relay_b.url, runner_key_path, tok_b
        ),
    )
    .unwrap();

    let (daemon_stop, daemon_task) = start_shared_test_daemon(&machine, &workspace).await;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let sup_machine = machine.clone();
    let supervisor = tokio::spawn(async move {
        uplink_supervised(&sup_machine, EdgeSelection::All, machine_id, shutdown_rx).await
    });

    // Both edges dial their own relays concurrently.
    let (wire_a, wire_b) = tokio::join!(relay_a.accept_wire(), relay_b.accept_wire());

    // Zero credential bleed: each relay saw ONLY its own bearer token.
    assert!(
        relay_a
            .seen_auth_headers()
            .iter()
            .all(|h| h.as_deref() == Some("Bearer secret-token-alpha"))
    );
    assert!(
        relay_b
            .seen_auth_headers()
            .iter()
            .all(|h| h.as_deref() == Some("Bearer secret-token-beta"))
    );

    // Status reports both edges running; a conflicting --name alpha is refused.
    let statuses = edge_statuses(&home).unwrap();
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().all(|s| s.running && s.consented));
    let (_, dummy_rx) = tokio::sync::watch::channel(false);
    let race = uplink_supervised(
        &machine,
        EdgeSelection::Named("alpha".into()),
        machine_id,
        dummy_rx,
    )
    .await
    .unwrap_err();
    assert!(race.message().contains("already running"), "{race}");

    // Cross-host TLS pin check: Host B presenting beta_key on Edge A's wire is refused.
    let wrong_tls = carrier::authenticate(
        wire_a,
        &relay_a.relay,
        Role::Host,
        beta_key.clone(),
        pin(&runner_key),
    )
    .await;
    assert!(wrong_tls.is_err(), "wrong host key must fail TLS pin");

    // Edge A reconnects cleanly after the rejected peer; verify cross-home Bind refusal.
    let wire_a_spoof = relay_a.accept_wire().await;
    let mut spoof_tls = carrier::authenticate(
        wire_a_spoof,
        &relay_a.relay,
        Role::Host,
        alpha_key.clone(),
        pin(&runner_key),
    )
    .await
    .unwrap();
    spoof_tls.write_u8(Intent::Bind as u8).await.unwrap();
    spoof_tls.flush().await.unwrap();
    let _hello = read_first(&mut spoof_tls).await.unwrap();
    let spoof_bind = plakous::runner::protocol::Bind {
        host_id: home_b.into(),
        host_instance: "00000000-0000-4000-8000-0000000000e1".into(),
        version: machine.version.clone(),
        inspect: false,
    };
    spoof_tls
        .write_all(&frame::encode(&HostFrame::Bind(spoof_bind)).unwrap())
        .await
        .unwrap();
    spoof_tls.flush().await.unwrap();
    assert!(
        read_first(&mut spoof_tls).await.is_err(),
        "Edge A must refuse a Bind frame claiming Host B's home_id"
    );

    // Now connect Host A on Edge A and Host B on Edge B simultaneously.
    let wire_a_ok = relay_a.accept_wire().await;
    let (mut tls_a, mut tls_b) = tokio::join!(
        async {
            let mut s = carrier::authenticate(
                wire_a_ok,
                &relay_a.relay,
                Role::Host,
                alpha_key.clone(),
                pin(&runner_key),
            )
            .await
            .unwrap();
            s.write_u8(Intent::Bind as u8).await.unwrap();
            s.flush().await.unwrap();
            s
        },
        async {
            let mut s = carrier::authenticate(
                wire_b,
                &relay_b.relay,
                Role::Host,
                beta_key.clone(),
                pin(&runner_key),
            )
            .await
            .unwrap();
            s.write_u8(Intent::Bind as u8).await.unwrap();
            s.flush().await.unwrap();
            s
        }
    );
    let _ = (&mut tls_a, &mut tls_b);

    let bind_a = plakous::runner::protocol::Bind {
        host_id: home_a.into(),
        host_instance: "00000000-0000-4000-8000-0000000000a9".into(),
        version: machine.version.clone(),
        inspect: false,
    };
    let bind_b = plakous::runner::protocol::Bind {
        host_id: home_b.into(),
        host_instance: "00000000-0000-4000-8000-0000000000b9".into(),
        version: machine.version.clone(),
        inspect: false,
    };
    let ((client_a, hello_a), (client_b, hello_b)) = tokio::join!(
        async {
            Loopback::connect(tls_a, bind_a, ClientWindows::default())
                .await
                .unwrap()
        },
        async {
            Loopback::connect(tls_b, bind_b, ClientWindows::default())
                .await
                .unwrap()
        }
    );

    // Both hosts observe the EXACT SAME runner_id and shared daemon instance!
    assert_eq!(hello_a.runner_id, expected_runner_id);
    assert_eq!(hello_b.runner_id, expected_runner_id);
    assert_eq!(hello_a.instance, hello_b.instance);

    // Execute concurrent commands from Host A and Host B simultaneously.
    let (out_a, out_b) = tokio::join!(
        run_echo_over_client(&client_a, &workspace, "from-host-alpha", 1),
        run_echo_over_client(&client_b, &workspace, "from-host-beta", 2),
    );
    assert_eq!(out_a, "from-host-alpha");
    assert_eq!(out_b, "from-host-beta");

    drop((client_a, client_b));
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not shut down cleanly")
        .unwrap()
        .unwrap();

    // Locks are cleanly released after graceful shutdown.
    let after = edge_statuses(&home).unwrap();
    assert!(after.iter().all(|s| !s.running));

    let _ = daemon_stop.send(()).await;
    daemon_task.await.unwrap();
}

/// Fault isolation: Edge A suffers 401 auth rejection, 503 relay failure, and
/// bad token permissions while Edge B serves requests continuously with zero
/// interruption or credential bleed, and Edge A reconnects once restored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_edge_fault_isolation_and_recovery() {
    use crate::fixture::{ClientWindows, Loopback};

    let temp = short_private_dir();
    let root = temp.path().canonicalize().unwrap();
    let workspace = root.join("work");
    std::fs::create_dir(&workspace).unwrap();
    let secrets = root.join("edge");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();

    let machine = Machine {
        home: root.join("plak"),
        version: fixture_bind().version,
        host_instance: String::new(),
    };
    let home = machine.runner_home();
    std::fs::create_dir_all(home.root()).unwrap();
    std::fs::set_permissions(home.root(), std::fs::Permissions::from_mode(0o700)).unwrap();

    let machine_id = "33333333444455556666777788889999";
    let fp = fingerprint(machine_id);
    let home_a = "00000000-0000-4000-8000-0000000000c1";
    let home_b = "00000000-0000-4000-8000-0000000000d2";

    let alpha_key_path = secrets.join("host-a.key");
    let beta_key_path = secrets.join("host-b.key");
    let runner_key_path = secrets.join("runner.key");
    let alpha_pub = keys::generate(&alpha_key_path, false).unwrap();
    let beta_pub = keys::generate(&beta_key_path, false).unwrap();
    let _runner_pub = keys::generate(&runner_key_path, false).unwrap();
    let alpha_key = keys::load(&alpha_key_path).unwrap();
    let beta_key = keys::load(&beta_key_path).unwrap();
    let runner_key = keys::load(&runner_key_path).unwrap();

    let tok_a = secrets.join("a.token");
    let tok_b = secrets.join("b.token");
    std::fs::write(&tok_a, "fault-token-alpha\n").unwrap();
    std::fs::write(&tok_b, "healthy-token-beta\n").unwrap();
    // Start Edge A misconfigured with unsafe 0644 token permissions to prove
    // startup fault isolation does not block healthy Edge B!
    std::fs::set_permissions(&tok_a, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&tok_b, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut relay_a = MockRelay::start("prod", &fp, home_a, "fault-token-alpha").await;
    let mut relay_b = MockRelay::start("staging", &fp, home_b, "healthy-token-beta").await;

    std::fs::write(
        home.config_path(),
        format!(
            "roots = [{:?}]\nhosts = [{home_a:?}, {home_b:?}]\n\
             [edges.alpha]\nurl = {:?}\nkey_file = {:?}\ntoken_file = {:?}\n[edges.alpha.host_keys]\n{home_a:?} = {alpha_pub:?}\n\
             [edges.beta]\nurl = {:?}\nkey_file = {:?}\ntoken_file = {:?}\n[edges.beta.host_keys]\n{home_b:?} = {beta_pub:?}\n",
            workspace, relay_a.url, runner_key_path, tok_a, relay_b.url, runner_key_path, tok_b
        ),
    )
    .unwrap();

    let (daemon_stop, daemon_task) = start_shared_test_daemon(&machine, &workspace).await;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let sup_machine = machine.clone();
    let supervisor = tokio::spawn(async move {
        uplink_supervised(&sup_machine, EdgeSelection::All, machine_id, shutdown_rx).await
    });

    // Edge B connects and serves immediately even though Edge A has unsafe 0644 token perms!
    let wire_b = relay_b.accept_wire().await;
    let mut tls_b = carrier::authenticate(
        wire_b,
        &relay_b.relay,
        Role::Host,
        beta_key.clone(),
        pin(&runner_key),
    )
    .await
    .unwrap();
    tls_b.write_u8(Intent::Bind as u8).await.unwrap();
    tls_b.flush().await.unwrap();
    let bind_b = plakous::runner::protocol::Bind {
        host_id: home_b.into(),
        host_instance: "00000000-0000-4000-8000-0000000000d9".into(),
        version: machine.version.clone(),
        inspect: false,
    };
    let (client_b, _) = Loopback::connect(tls_b, bind_b, ClientWindows::default())
        .await
        .unwrap();
    assert_eq!(
        run_echo_over_client(&client_b, &workspace, "beta-during-a-0644", 10).await,
        "beta-during-a-0644"
    );
    // Edge A must not even have dialed while its token file was 0644.
    assert_eq!(relay_a.seen_auth_headers(), Vec::<Option<String>>::new());

    // Now fix Edge A's token permissions to 0600, but make Relay A reject with 401 then 503.
    relay_a.set_status(401);
    std::fs::set_permissions(&tok_a, std::fs::Permissions::from_mode(0o600)).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while relay_a.seen_auth_headers().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Edge A never retried after token permissions were fixed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Edge B continues serving commands uninterrupted while Edge A gets 401.
    assert_eq!(
        run_echo_over_client(&client_b, &workspace, "beta-during-a-401", 11).await,
        "beta-during-a-401"
    );

    // Switch Relay A to 503; Edge B stays completely unaffected.
    relay_a.set_status(503);
    let before_503 = relay_a.seen_auth_headers().len();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while relay_a.seen_auth_headers().len() <= before_503 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Edge A did not retry during 503"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        run_echo_over_client(&client_b, &workspace, "beta-during-a-503", 12).await,
        "beta-during-a-503"
    );

    // Restore Relay A to healthy: Edge A reconnects cleanly and serves commands!
    relay_a.set_status(0);
    let wire_a = relay_a.accept_wire().await;
    let mut tls_a = carrier::authenticate(
        wire_a,
        &relay_a.relay,
        Role::Host,
        alpha_key.clone(),
        pin(&runner_key),
    )
    .await
    .unwrap();
    tls_a.write_u8(Intent::Bind as u8).await.unwrap();
    tls_a.flush().await.unwrap();
    let bind_a = plakous::runner::protocol::Bind {
        host_id: home_a.into(),
        host_instance: "00000000-0000-4000-8000-0000000000c9".into(),
        version: machine.version.clone(),
        inspect: false,
    };
    let (client_a, _) = Loopback::connect(tls_a, bind_a, ClientWindows::default())
        .await
        .unwrap();
    assert_eq!(
        run_echo_over_client(&client_a, &workspace, "alpha-recovered", 13).await,
        "alpha-recovered"
    );

    // Drop Edge A abruptly; verify Edge B is unaffected and Edge A reconnects again!
    relay_a.drop_active();
    assert_eq!(
        run_echo_over_client(&client_b, &workspace, "beta-during-a-drop", 14).await,
        "beta-during-a-drop"
    );
    let wire_a_again = relay_a.accept_wire().await;
    let mut tls_a_again = carrier::authenticate(
        wire_a_again,
        &relay_a.relay,
        Role::Host,
        alpha_key.clone(),
        pin(&runner_key),
    )
    .await
    .unwrap();
    tls_a_again.write_u8(Intent::Bind as u8).await.unwrap();
    tls_a_again.flush().await.unwrap();
    let _hello_again = read_first(&mut tls_a_again).await.unwrap();

    // Revoking Edge A in runner.toml drops ONLY Edge A's authenticated link while Edge B stays healthy!
    std::fs::write(
        home.config_path(),
        format!(
            "roots = [{:?}]\nhosts = [{home_b:?}]\n\
             [edges.beta]\nurl = {:?}\nkey_file = {:?}\ntoken_file = {:?}\n[edges.beta.host_keys]\n{home_b:?} = {beta_pub:?}\n",
            workspace, relay_b.url, runner_key_path, tok_b
        ),
    )
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(4), tls_a_again.read_u8())
            .await
            .expect("revoked Edge A did not close")
            .is_err(),
        "revoked Edge A must close"
    );
    assert_eq!(
        run_echo_over_client(&client_b, &workspace, "beta-after-a-revoked", 15).await,
        "beta-after-a-revoked"
    );

    // Verify ZERO credential bleed across all attempts on both relays.
    assert!(
        relay_a
            .seen_auth_headers()
            .iter()
            .all(|h| h.as_deref() == Some("Bearer fault-token-alpha"))
    );
    assert!(
        relay_b
            .seen_auth_headers()
            .iter()
            .all(|h| h.as_deref() == Some("Bearer healthy-token-beta"))
    );

    drop((client_a, client_b));
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), supervisor)
        .await
        .expect("supervisor did not shut down cleanly")
        .unwrap()
        .unwrap();
    let _ = daemon_stop.send(()).await;
    daemon_task.await.unwrap();
}
