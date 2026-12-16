//! A gateway served over its real Unix listener, for unit tests here and in
//! the crates that build on this one.

#![allow(clippy::unwrap_used, reason = "isolated offline gateway fixture")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};

use plakd_accounts::home::{AccountHome, SecretHome as _};

use super::{GatewayAddress, ServerConfig};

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
        Self::start_with(paths, state, super::Composition::default())
    }

    /// Serves `paths`' gateway composed as `composition` describes.
    ///
    /// # Panics
    /// The fixture cannot start; it is a test fixture.
    pub fn start_with(paths: &AccountHome, state: &Path, composition: super::Composition) -> Self {
        Self::start_configured(paths, state, composition, "")
    }

    /// Serves `paths`' gateway with `tables` appended to its `gateway.toml`,
    /// such as an `[openai_compat]` table.
    ///
    /// # Panics
    /// The fixture cannot start; it is a test fixture.
    pub fn start_configured(
        paths: &AccountHome,
        state: &Path,
        composition: super::Composition,
        tables: &str,
    ) -> Self {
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
            let accounts =
                super::accounts::NativeAccounts::open(config.state_root.clone(), paths.clone())?
                    .with_before_refresh(composition.before_refresh);
            let instance = plakous::gateway::server::new_instance().unwrap();
            let bridge = super::ops::OpsBridge::new(accounts, instance)
                .with_openai_compat(config.openai_compat.is_some())
                .with_mcp(config.mcp.keys().cloned());
            let gateway = super::service::Gateway::open_with(
                &paths,
                config,
                Box::new(bridge),
                composition.custody,
            )?;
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
        let response = super::client::admin(&self.address(), None, &AdminRequest::Drain {});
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
