//! `plakd`'s side of a configured gateway: account commands forwarded to it
//! and the gateway grammar.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use crate::home::paths::PlakPaths;

fn home() -> (tempfile::TempDir, PlakPaths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = PlakPaths::explicit(dir.path().join("plak"));
    std::fs::create_dir_all(paths.home()).unwrap();
    std::fs::set_permissions(paths.home(), std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, paths)
}

#[test]
fn overdue_status_advisory_waits_for_a_gateway_reply() -> Result<(), Box<dyn std::error::Error>> {
    let (root, paths) = home();
    let state = root.path().join("state");
    let after = plakous::model::Timestamp::new(1_802_563_200, 0)?;
    let services =
        crate::shell::services::Services::for_home_with_state(paths.clone(), state.clone())
            .with_test_clock(Arc::new(plakous::model::FixedClock::new(after)));
    for available in [false, true] {
        let gateway = available.then(|| super::test_service::GatewayFixture::start(&paths, &state));
        if let Some(gateway) = &gateway {
            std::fs::write(
                paths.config_file(),
                format!("[gateway]\naddress = {:?}\n", gateway.address().label()),
            )?;
        }
        for args in [&["status"][..], &["status", "codex"][..]] {
            let command = crate::cli::parse(args.iter().map(std::ffi::OsString::from))?;
            let mut stdout = Vec::new();
            let outcome = super::try_remote_account(
                &services,
                &command,
                &mut std::io::empty(),
                &mut stdout,
                &mut Vec::new(),
            );
            if available {
                assert!(outcome?.is_some());
                let stdout = String::from_utf8(stdout)?;
                assert!(stdout.starts_with("via gateway "), "{stdout}");
                assert!(
                    stdout.contains("Codex OAuth compatibility review was due"),
                    "{stdout}"
                );
                assert!(
                    stdout.contains("this date does not disable the route"),
                    "{stdout}"
                );
            } else {
                assert!(outcome.is_err());
                assert!(stdout.is_empty(), "{args:?} must refuse without stdout");
            }
        }
    }
    Ok(())
}

#[test]
fn gateway_grammar_parses_the_service_verbs() {
    use crate::command::{Command, GatewayCommand};
    let parsed = crate::cli::parse(
        [
            "gateway",
            "caller",
            "add",
            "host",
            "--source",
            "127.0.0.1/32",
        ]
        .map(std::ffi::OsString::from),
    )
    .unwrap();
    assert!(matches!(
        parsed,
        Command::Gateway(GatewayCommand::CallerAdd { relay, .. }) if relay.is_empty()
    ));
    let scoped = crate::cli::parse(
        [
            "gateway",
            "caller",
            "add",
            "fixture",
            "--source",
            "127.0.0.1/32",
            "--relay",
            "anthropic",
            "--relay",
            "openai/work",
        ]
        .map(std::ffi::OsString::from),
    )
    .unwrap();
    assert!(matches!(
        scoped,
        Command::Gateway(GatewayCommand::CallerAdd { relay, admin, .. })
            if relay == ["anthropic", "openai/work"] && admin.is_empty()
    ));
    let drained = crate::cli::parse(["gateway", "drain"].map(std::ffi::OsString::from)).unwrap();
    assert!(matches!(drained, Command::Gateway(GatewayCommand::Drain)));
}

/// `run`, `continue` and `models` are not admin verbs: under a configured
/// gateway they run in this process, whose routes relay through the
/// gateway, and they neither hold nor create the subscription store.
#[test]
fn model_commands_run_in_process_under_a_configured_gateway_without_the_store() {
    let (dir, paths) = home();
    std::fs::write(
        paths.config_file(),
        "[gateway]\naddress = \"unix:/tmp/plak-model-commands.sock\"\n",
    )
    .unwrap();
    let state = dir.path().join("host-state");
    std::fs::create_dir_all(&state).unwrap();
    let services =
        crate::shell::services::Services::for_home_with_state(paths.clone(), state.clone());
    for args in [
        &["models", "codex"][..],
        &["run", "--model", "m", "--provider", "claude", "--", "hello"][..],
    ] {
        let command = crate::cli::parse(args.iter().map(std::ffi::OsString::from)).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let forwarded = super::try_remote_account(
            &services,
            &command,
            &mut std::io::empty(),
            &mut stdout,
            &mut stderr,
        )
        .unwrap();
        assert!(forwarded.is_none(), "{args:?} must run in this process");
        assert!(stdout.is_empty(), "{args:?} is not an admin verb");
        let app = crate::commands::application::PlakousApplication::new(
            state.clone(),
            None,
            services.custody().unwrap(),
        )
        .unwrap();
        assert!(app.custody.gateway().is_some());
    }
    assert!(
        !state.join("plak/subscriptions").exists(),
        "a gateway process must not create its subscription store"
    );
}
