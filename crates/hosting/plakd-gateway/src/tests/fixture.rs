//! A gateway served over its real Unix listener.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};

use plakd_accounts::home::{AccountHome, SecretHome as _};

use crate::{GatewayAddress, ServerConfig};

/// One served gateway; dropping it drains the service.
pub struct GatewayFixture {
    socket: tempfile::TempDir,
    served: Option<JoinHandle<Result<(), String>>>,
}

impl GatewayFixture {
    /// Serves `paths`' gateway over the logins under `state`.
    ///
    /// # Panics
    /// The fixture cannot start; it is a test fixture.
    pub fn start(paths: &AccountHome, state: &Path) -> Self {
        Self::start_configured(paths, state, "")
    }

    /// Serves `paths`' gateway with `tables` appended to its `gateway.toml`,
    /// such as an `[openai_compat]` table.
    ///
    /// # Panics
    /// The fixture cannot start; it is a test fixture.
    pub fn start_configured(paths: &AccountHome, state: &Path, tables: &str) -> Self {
        Self::start_with(paths, state, tables, None)
    }

    /// Serves `paths`' gateway with its Anthropic upstream at loopback `port`.
    ///
    /// # Panics
    /// The fixture cannot start; it is a test fixture.
    pub fn start_with_anthropic_at(paths: &AccountHome, state: &Path, port: u16) -> Self {
        Self::start_with(paths, state, "", Some(port))
    }

    fn start_with(paths: &AccountHome, state: &Path, tables: &str, anthropic: Option<u16>) -> Self {
        paths.ensure_layout().unwrap();
        let base = if cfg!(target_os = "macos") {
            std::path::PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let socket = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(base)
            .unwrap();
        let listener = socket.path().join("g");
        std::fs::create_dir_all(state).unwrap();
        let config = ServerConfig::parse(
            paths,
            &format!(
                "socket = {:?}\nstate_root = {:?}\n{tables}",
                listener.to_str().unwrap(),
                state.to_str().unwrap(),
            ),
        )
        .unwrap();
        let paths = paths.clone();
        let served = std::thread::spawn(move || {
            let mut gateway = crate::service::Gateway::open_with(&paths, config)?;
            if let Some(port) = anthropic {
                gateway = gateway.anthropic_at(port);
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            gateway.serve_on(runtime)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::os::unix::net::UnixStream::connect(&listener).is_err() {
            assert!(
                !served.is_finished(),
                "gateway exited before accepting: {:?}",
                served.join().unwrap()
            );
            assert!(Instant::now() < deadline, "gateway did not accept");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self {
            socket,
            served: Some(served),
        }
    }

    /// The fixture's Unix listener.
    #[must_use]
    pub fn address(&self) -> GatewayAddress {
        GatewayAddress::Unix(self.socket.path().join("g"))
    }
}

impl Drop for GatewayFixture {
    fn drop(&mut self) {
        let response = crate::client::admin(&self.address(), None, &AdminRequest::Drain {});
        if matches!(response, Ok(AdminResponse::Draining {}))
            && let Some(served) = self.served.take()
        {
            let drained = served.join();
            if !std::thread::panicking() {
                drained.unwrap().unwrap();
            }
        } else if !std::thread::panicking() {
            panic!("could not drain fixture gateway: {response:?}");
        }
    }
}
