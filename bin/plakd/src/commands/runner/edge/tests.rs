use super::*;
use sha2::{Digest as _, Sha256};
use std::os::unix::fs::PermissionsExt as _;

const HOME: &str = "00000000-0000-4000-8000-000000000001";

/// A product home names an edge runner or an ssh runner, never both, and
/// only over a private `wss://` route.
#[test]
fn edge_transport_is_exclusive_of_ssh() {
    use crate::product_config::{ProductConfig, RunnerConfig};
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut public = Vec::new();
    key_command(
        &temp.path().canonicalize().unwrap().join("key"),
        Some(false),
        &mut public,
    )
    .unwrap();
    let public = String::from_utf8(public).unwrap();
    let route = format!(
        "wss://edge.invalid/v1/test/{}/{HOME}",
        hex_digest(&Sha256::digest("fixture-machine"))
    );
    assert!(Relay::parse(&route).is_ok());
    let config = format!(
        "[runners.build]\nedge_url = {route:?}\nrunner_public_key = {:?}\nedge_key_file = '/private/key'\nedge_token_file = '/private/token'\n",
        public.trim()
    );
    assert!(matches!(
        ProductConfig::parse(&config).unwrap().runners["build"],
        RunnerConfig::Edge(_)
    ));
    assert!(ProductConfig::parse(&(config.clone() + "ssh = 'fixture'\n")).is_err());
    assert!(ProductConfig::parse(&config.replace("wss://", "ws://")).is_err());
    assert!(ProductConfig::parse(&config.replace("/private/key", "relative")).is_err());
}
