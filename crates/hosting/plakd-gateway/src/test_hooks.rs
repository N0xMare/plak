//! Repository test hooks a spawned gateway service reads, compiled only
//! with the `test-support` feature.

/// Dials the Anthropic upstream at the loopback port the repository gate
/// names in `PLAK_TEST_GATEWAY_ANTHROPIC_PORT`; every pin check still runs on
/// the logical origin.
pub(crate) fn gateway_loopback_anthropic<S: plakous::gateway::server::GatewayService>(
    server: plakous::gateway::server::RelayServer<S>,
) -> Result<plakous::gateway::server::RelayServer<S>, String> {
    let Some(port) = std::env::var_os("PLAK_TEST_GATEWAY_ANTHROPIC_PORT") else {
        return Ok(server);
    };
    let port = port
        .to_str()
        .and_then(|value| value.parse().ok())
        .ok_or("invalid test gateway Anthropic port")?;
    plakous_offline_crash_harness::with_gateway_loopback(server, "https://api.anthropic.com", port)
        .map_err(|error| error.to_string())
}

/// Publishes the bound TCP port to `PLAK_TEST_GATEWAY_BOUND_PORT_FILE`.
pub(crate) fn gateway_bound_port(port: u16) -> Result<(), String> {
    use std::io::Write as _;

    if let Some(path) = std::env::var_os("PLAK_TEST_GATEWAY_BOUND_PORT_FILE") {
        let mut file = std::fs::File::create_new(path).map_err(|error| error.to_string())?;
        writeln!(file, "{port}").map_err(|error| error.to_string())?;
    }
    Ok(())
}
