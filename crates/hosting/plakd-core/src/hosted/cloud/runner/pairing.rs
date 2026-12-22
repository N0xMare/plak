//! The Home pairing proof (chapter 04 §2.9): a pin is saved only after an
//! authenticated edge bind as this home proves the runner's endpoint key,
//! machine and protocol version, and the runner admits the bound host.

use std::rc::Rc;

use plakous::runner::protocol::{HostFrame, RunnerFrame, VersionTriple};
use serde::Serialize;

use super::channel::{RelayHost, RelayLegOpener};
use super::{CONTROL_WINDOW_MS, Expected, Link, LinkError};
use crate::hosted::cloud::line::actor::HostError;

/// The proved endpoint pin to save on Home.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PairingPin {
    /// The runner's physical-machine identity.
    pub machine: String,
    /// The runner's printed public endpoint key.
    pub runner_key: String,
    /// The hosted endpoint's printed public key.
    pub host_key: String,
}

/// The complete pairing proof returned to Home once the runner admits the bind.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProvenPairing {
    /// The proved endpoint pin.
    pub pin: PairingPin,
    /// The runner's stable identity.
    pub runner_id: String,
    /// The relay route URL the proof bound over.
    pub relay: String,
}

/// Proves a candidate pairing over the relay and returns the pin to save.
///
/// # Errors
/// Refuses a malformed relay URL or key, an unreachable or mismatched runner,
/// or a runner that does not admit this home's bind.
pub async fn prove_pairing(
    opener: Rc<dyn RelayLegOpener>,
    home: String,
    instance: String,
    version: VersionTriple,
    key: &str,
    relay: &str,
    runner_key: &str,
) -> Result<ProvenPairing, HostError> {
    let (host, machine) = RelayHost::candidate(opener, &home, relay, key, runner_key)?;
    let expected = Expected {
        home,
        instance,
        version,
        machine,
        pin: None,
    };
    let link = Link::connect(&host, expected).await?;
    let request_id = link.next_id();
    let admitted = link
        .exchange(&host, HostFrame::Lines { request_id }, CONTROL_WINDOW_MS)
        .await;
    let hello = link.hello().clone();
    link.close();
    match admitted {
        Ok(RunnerFrame::Lines { .. }) => {}
        Ok(_) => return Err("the runner did not admit this home's bind".into()),
        Err(error) => return Err(Box::new(error)),
    }
    let machine = hello
        .machine_id
        .ok_or(LinkError::Refused("runner has no machine identity"))?;
    Ok(ProvenPairing {
        pin: PairingPin {
            machine,
            runner_key: runner_key.to_owned(),
            host_key: host.host_key(),
        },
        runner_id: hello.runner_id,
        relay: relay.to_owned(),
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::sync::Arc;

    use plakous::model::{Clock, SystemClock};

    use super::*;
    use crate::hosted::cloud::line::actor::LocalFuture;
    use crate::hosted::cloud::runner::carrier::{generate_key, printed_public_key, private_key};
    use crate::hosted::cloud::runner::channel::RelaySocket;

    struct NeverOpener;

    impl RelayLegOpener for NeverOpener {
        fn open_leg<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> LocalFuture<'a, Result<Rc<dyn RelaySocket>, HostError>> {
            Box::pin(async { Err("must not open leg for invalid route".into()) })
        }
        fn spawn(&self, _: LocalFuture<'static, ()>) {}
        fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
            Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
        }
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::new(SystemClock)
        }
        fn report(&self, _: &str) {}
    }

    #[tokio::test]
    async fn prove_pairing_refuses_malformed_route_before_opening_leg() {
        let host_priv = generate_key().unwrap();
        let runner_priv = generate_key().unwrap();
        let runner_pub = printed_public_key(&private_key(&runner_priv).unwrap());
        let err = prove_pairing(
            Rc::new(NeverOpener),
            "home-1".to_owned(),
            "home:1".to_owned(),
            VersionTriple::current("rev", "test"),
            &host_priv,
            "wss://relay.example/v1/prod/not-64-hex/other-home",
            &runner_pub,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("relay URL"),
            "unexpected error: {err}"
        );
    }
}
