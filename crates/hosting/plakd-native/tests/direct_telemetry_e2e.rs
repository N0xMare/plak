//! End-to-end integration test for Proposal C (direct read-only client → runner
//! telemetry over mTLS 1.3 with pinned RFC 7250 Ed25519 raw public keys).
//!
//! Wires the real `plakd-runner` telemetry listener, the real `plak-client`
//! `DirectStream` connector, and `plak-ui-core::Client` together locally over
//! loopback with zero external network or production state.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "integration test")]

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use plak_client::DirectMachineConfig;
use plak_client::telemetry::{DirectMode, DirectStream, generate_client_key};
use plak_ui_core::{Action, Change, Client, LinkEvent, TelemetrySource, Watch};
use plakd_runner::home::RunnerHome;
use plakd_runner::machine::Machine;
use plakd_runner::telemetry::{InitTelemetry, init_telemetry, serve_listener_for_machine};
use plakous::runner::protocol::VersionTriple;
use tokio::net::TcpListener;
use tokio::sync::watch;

#[tokio::test]
async fn direct_client_runner_e2e_auth_streaming_mode_switch_and_host_fallback() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path().canonicalize().unwrap();
    let runner_dir = root.join("runner-home");
    let client_dir = root.join("client-home");
    std::fs::create_dir_all(&runner_dir).unwrap();
    std::fs::create_dir_all(&client_dir).unwrap();
    std::fs::set_permissions(&client_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // 1. Generate client telemetry key (0600) and a rogue unauthorized client key.
    let client_key = client_dir.join("client.key");
    let client_pub = generate_client_key(&client_key, false).unwrap();
    let rogue_key = client_dir.join("rogue.key");
    let _rogue_pub = generate_client_key(&rogue_key, false).unwrap();

    // 2. Bind ephemeral loopback port and initialize runner [telemetry] via real onboarding.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let runner_home = RunnerHome::of(&runner_dir, &VersionTriple::current("e2e", "test"));
    let init = init_telemetry(
        &runner_home,
        &InitTelemetry {
            listen: addr.to_string(),
            allow_lan: false,
            key_file: None,
            authorized_clients: vec![client_pub],
            include_processes: true,
            replace_key: false,
            force: false,
        },
    )
    .unwrap();
    let runner_cfg = runner_home.config().unwrap().telemetry.unwrap();

    let machine = Machine {
        home: runner_dir,
        version: VersionTriple::current("e2e", "test"),
        host_instance: "e2e".into(),
    };
    let (stop_tx, stop_rx) = watch::channel(false);
    let serve_task = {
        let cfg = runner_cfg.clone();
        let machine = machine.clone();
        let stop_rx = stop_rx.clone();
        tokio::spawn(
            async move { serve_listener_for_machine(listener, &cfg, &machine, stop_rx).await },
        )
    };

    // 3. Egress guard blocks public IPs before dialing.
    let public_cfg = DirectMachineConfig {
        addr: "1.1.1.1:9477".into(),
        public_key: init.public_key.clone(),
        client_key_file: client_key.clone(),
        runner_id: init.runner_id.clone(),
        allow_lan: false,
    };
    assert!(
        DirectStream::connect(&public_cfg, DirectMode::Summary)
            .await
            .is_err(),
        "public IP must be blocked before dial"
    );

    // 4. Unauthorized client key is refused by runner's mTLS 1.3 allowlist.
    let rogue_cfg = DirectMachineConfig {
        addr: addr.to_string(),
        public_key: init.public_key.clone(),
        client_key_file: rogue_key,
        runner_id: init.runner_id.clone(),
        allow_lan: false,
    };
    if let Ok(mut rogue_stream) = DirectStream::connect(&rogue_cfg, DirectMode::Summary).await {
        assert!(
            rogue_stream.next_snapshot().await.is_err(),
            "unauthorized client must not receive any snapshot"
        );
    }

    // 5. Wrong pinned runner public key is refused by client's ServerCertVerifier.
    let wrong_server_pub = generate_client_key(&client_dir.join("other.key"), false).unwrap();
    let wrong_pin_cfg = DirectMachineConfig {
        addr: addr.to_string(),
        public_key: wrong_server_pub,
        client_key_file: client_key.clone(),
        runner_id: init.runner_id.clone(),
        allow_lan: false,
    };
    assert!(
        DirectStream::connect(&wrong_pin_cfg, DirectMode::Summary)
            .await
            .is_err(),
        "wrong server public key pin must be rejected"
    );

    // 6. Wrong runner_id ALPN is refused during handshake.
    let wrong_id_cfg = DirectMachineConfig {
        addr: addr.to_string(),
        public_key: init.public_key.clone(),
        client_key_file: client_key.clone(),
        runner_id: "r-different-machine".into(),
        allow_lan: false,
    };
    assert!(
        DirectStream::connect(&wrong_id_cfg, DirectMode::Summary)
            .await
            .is_err(),
        "wrong runner_id ALPN must be rejected"
    );

    // 7. Authorized client connects in Summary mode, switches live to Detail mode,
    //    and feeds real snapshots into plak_ui_core::Client.
    let valid_cfg = DirectMachineConfig {
        addr: addr.to_string(),
        public_key: init.public_key.clone(),
        client_key_file: client_key,
        runner_id: init.runner_id.clone(),
        allow_lan: false,
    };
    let mut stream = DirectStream::connect(&valid_cfg, DirectMode::Summary)
        .await
        .unwrap();
    let summary = tokio::time::timeout(Duration::from_secs(6), stream.next_snapshot())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.runner_id, init.runner_id);
    assert!(summary.live);
    assert!(summary.detail.is_none());
    assert!(summary.readings.memory_total.is_some());

    let mut ui = Client::default();
    let now = 1_750_000_000u64;
    let _ = ui.apply(Action::Link(LinkEvent::Connected(Vec::new())), now);
    let _ = ui.apply(Action::Watch(Some(Watch::One("local-box".into()))), now);
    let changes = ui.apply(
        Action::DirectSnapshot {
            name: "local-box".into(),
            snapshot: Box::new(summary),
        },
        now,
    );
    assert!(changes.iter().any(|c| matches!(c, Change::Monitor)));
    assert_eq!(
        ui.monitor().get("local-box").unwrap().source,
        TelemetrySource::Direct
    );

    // Switch live on the same persistent mTLS 1.3 connection to Detail mode.
    // Mode switching is asynchronous, so skip any already-queued summary frame.
    stream.set_mode(DirectMode::Detail).await.unwrap();
    let detail_snap = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let snap = stream.next_snapshot().await.unwrap();
            if snap.detail.is_some() {
                return snap;
            }
        }
    })
    .await
    .unwrap();
    let detail = detail_snap.detail.as_ref().expect("detail expected");
    assert!(detail.processes.is_some());
    assert!(
        detail
            .processes
            .as_ref()
            .unwrap()
            .iter()
            .all(|p| p.plak.is_none()),
        "Plak command outlines must always be stripped on direct telemetry"
    );

    let _ = ui.apply(
        Action::DirectSnapshot {
            name: "local-box".into(),
            snapshot: Box::new(detail_snap),
        },
        now + 2,
    );
    assert!(
        ui.monitor()
            .get("local-box")
            .unwrap()
            .last
            .as_ref()
            .unwrap()
            .detail
            .is_some()
    );

    // Disconnect -> plak-ui-core cleanly falls back to Host source and requests host route.
    drop(stream);
    let fallback = ui.apply(
        Action::DirectDisconnected {
            runner_id: init.runner_id.clone(),
            name: "local-box".into(),
        },
        now + 4,
    );
    assert_eq!(
        ui.monitor().get("local-box").unwrap().source,
        TelemetrySource::Host
    );
    assert!(
        fallback.iter().any(|c| matches!(c, Change::Call { .. })),
        "fallback to Host must trigger host poll"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), serve_task).await;
}

#[tokio::test]
async fn direct_telemetry_no_processes_flag_omits_process_table_completely() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path().canonicalize().unwrap();
    let runner_dir = root.join("runner-home");
    let client_dir = root.join("client-home");
    std::fs::create_dir_all(&runner_dir).unwrap();
    std::fs::create_dir_all(&client_dir).unwrap();
    std::fs::set_permissions(&client_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let client_key = client_dir.join("client.key");
    let client_pub = generate_client_key(&client_key, false).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let runner_home = RunnerHome::of(&runner_dir, &VersionTriple::current("e2e", "test"));
    let init = init_telemetry(
        &runner_home,
        &InitTelemetry {
            listen: addr.to_string(),
            allow_lan: false,
            key_file: None,
            authorized_clients: vec![client_pub],
            include_processes: false,
            replace_key: false,
            force: false,
        },
    )
    .unwrap();
    let runner_cfg = runner_home.config().unwrap().telemetry.unwrap();
    let machine = Machine {
        home: runner_dir,
        version: VersionTriple::current("e2e", "test"),
        host_instance: "e2e".into(),
    };
    let (stop_tx, stop_rx) = watch::channel(false);
    let serve_task = tokio::spawn(async move {
        serve_listener_for_machine(listener, &runner_cfg, &machine, stop_rx).await
    });

    let cfg = DirectMachineConfig {
        addr: addr.to_string(),
        public_key: init.public_key,
        client_key_file: client_key,
        runner_id: init.runner_id,
        allow_lan: false,
    };
    let mut stream = DirectStream::connect(&cfg, DirectMode::Detail)
        .await
        .unwrap();
    let snap = tokio::time::timeout(Duration::from_secs(6), stream.next_snapshot())
        .await
        .unwrap()
        .unwrap();
    let detail = snap.detail.expect("detail expected");
    assert!(
        detail.processes.is_none(),
        "include_processes=false must omit process list"
    );

    drop(stream);
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), serve_task).await;
}
