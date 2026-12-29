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
    let guard = consent_guard(&home, &endpoint, runner_pin);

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
            result = serve_link(b, endpoint, served, runner_key.clone(), pin(&host_key), guard, start) => {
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
        name: "worker".into(),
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
        name: "worker".into(),
        force: false,
        replace_key: true,
    };
    assert!(onboarding::init_edge_for(&machine, &args, &fingerprint("fixture")).is_err());
    assert_eq!(outside.read_dir().unwrap().count(), 0);
    assert!(!machine.runner_home().root().exists());
}
