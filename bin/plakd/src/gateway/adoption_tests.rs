//! In-place adoption: the gateway store is the host state home's exact bytes,
//! and a session bound on that path reopens through a separate local custody.

use std::path::Path;

use super::server_config::ServerConfig;
use crate::command::GatewayCommand;
use crate::home::paths::{self, PlakPaths};

fn home() -> (tempfile::TempDir, PlakPaths) {
    PlakPaths::isolated_test_home()
}

fn write_gateway(paths: &PlakPaths, body: &str) {
    std::fs::write(ServerConfig::path(paths), body).unwrap();
}

#[test]
fn an_absent_state_root_is_the_host_state_home() {
    let (_dir, paths) = home();
    let config = ServerConfig::parse(&paths, "").unwrap();
    let host = paths::application_state_home().unwrap();
    assert_eq!(
        config.state_root.as_os_str().as_encoded_bytes(),
        host.as_os_str().as_encoded_bytes()
    );
    ServerConfig::require_host_state_root(&config.state_root).unwrap();
}

#[test]
fn a_state_root_that_differs_by_one_byte_is_refused_without_opening_it() {
    let host = paths::application_state_home().unwrap();
    let mut slash = host.clone().into_os_string();
    slash.push("/");
    let drifted = Path::new(&slash);
    let error = ServerConfig::require_host_state_root(drifted).unwrap_err();
    assert!(
        error.contains("is not the host state home") && error.contains("no canonicalization"),
        "{error}"
    );
    let other = Path::new("/plak-gateway-not-the-host-state");
    assert_ne!(other, host.as_path());
    assert!(ServerConfig::require_host_state_root(other).is_err());
    assert!(!other.exists());
}

#[test]
fn serve_and_dry_status_refuse_a_foreign_state_root_before_creating_it() {
    let (dir, paths) = home();
    let foreign = dir.path().join("not-the-host-state");
    write_gateway(&paths, &format!("state_root = \"{}\"\n", foreign.display()));
    let served = super::serve(&paths).unwrap_err();
    assert!(served.contains("is not the host state home"), "{served}");
    assert!(!foreign.exists(), "serve must not create a foreign store");
    let mut stdout = Vec::new();
    let dry = super::execute(
        &crate::shell::services::Services::for_home(paths.clone()),
        GatewayCommand::Status { dry_run: true },
        &mut stdout,
    )
    .unwrap_err();
    assert!(
        dry.message().contains("is not the host state home"),
        "{dry}"
    );
    assert_eq!(stdout, Vec::<u8>::new());
    assert!(!foreign.exists());
}

#[test]
fn init_writes_no_key_directory_and_a_named_one_is_refused() {
    let (_dir, paths) = home();
    let error = ServerConfig::parse(&paths, "key_dir = \"/tmp/plak-gateway-keys\"\n").unwrap_err();
    assert!(error.contains("key_dir"), "{error}");
    let mut stdout = Vec::new();
    super::execute(
        &crate::shell::services::Services::for_home(paths.clone()),
        GatewayCommand::Init { tcp: None },
        &mut stdout,
    )
    .unwrap();
    let text = String::from_utf8(stdout).unwrap();
    assert!(!text.contains("key_dir"), "{text}");
    assert!(text.contains("state_root "));
    let file = std::fs::read_to_string(ServerConfig::path(&paths)).unwrap();
    assert!(!file.contains("key_dir"), "{file}");
    assert!(file.contains("state_root = \""));
}
