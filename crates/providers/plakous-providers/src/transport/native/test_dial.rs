//! The repository-only dial override for a direct client (`fault-injection`):
//! absent from product builds.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use super::hooks::{FrameSource, HookFuture, Relay};
use super::test_hop::HopFaults;
use super::{BodySource, PoolUse, RequestParts};
use crate::transport::{
    Bytes, Client, ErrorKind, ExchangeControl, Failure, Limits, Origin, Phase, Request, Response,
    TransmissionFact,
};

/// One explicit interruption for the repository's custody and gateway tests.
#[derive(Clone)]
pub struct FaultPlan {
    path: Option<String>,
    pub(super) point: Point,
}

#[derive(Clone)]
pub(super) enum Point {
    Connect,
    Hang(Duration),
    Stall(Duration),
    #[cfg(all(test, feature = "gateway-client", feature = "gateway-server"))]
    Relay(super::test_hop::Fixture),
}

impl FaultPlan {
    /// Select a single fixture, never an environment or process-wide plan.
    ///
    /// # Errors
    /// Returns an error for unknown fixtures.
    pub fn parse(spec: &str) -> Result<Self, &'static str> {
        let (path, spec) = match spec.strip_prefix("path=") {
            Some(route) => {
                let (path, rest) = route.split_once(',').ok_or("missing interruption")?;
                (Some(path.to_owned()), rest)
            }
            None => (None, spec),
        };
        let seconds = |value: &str| {
            value
                .parse()
                .map(Duration::from_secs)
                .map_err(|_| "invalid duration")
        };
        let point = if spec == "fault=connect" {
            Point::Connect
        } else if let Some(delay) = spec.strip_prefix("fault=hang,seconds=") {
            Point::Hang(seconds(delay)?)
        } else if let Some(delay) = spec.strip_prefix("fault=stall,after-bytes=0,seconds=") {
            Point::Stall(seconds(delay)?)
        } else {
            return Err("unknown interruption");
        };
        Ok(Self { path, point })
    }
}

struct DelayedBody {
    source: BodySource,
    delay: Option<Duration>,
}

impl FrameSource for DelayedBody {
    fn requires_end(&self) -> bool {
        false
    }

    fn cancel(&mut self) -> HookFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    fn frame(&mut self) -> HookFuture<'_, Option<Result<http_body::Frame<Bytes>, ErrorKind>>> {
        Box::pin(async move {
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
                self.delay = None;
            }
            self.source
                .frame()
                .await
                .map(|frame| frame.map_err(|_| ErrorKind::Protocol))
        })
    }
}

struct DialOverride {
    logical: Origin,
    dial: Origin,
    upstream: Client,
}

impl Relay for DialOverride {
    fn execute<'a>(
        &'a self,
        limits: &'a Limits,
        request: Request,
        control: ExchangeControl,
        // A direct client stand-in: `upstream` applies its own plan.
        _faults: HopFaults,
    ) -> HookFuture<'a, Result<Response, Failure>> {
        Box::pin(async move {
            let (origin, method, path, headers, body) = request.into_parts();
            let origin = if origin == self.logical {
                self.dial.clone()
            } else {
                origin
            };
            let request = Request::new(
                origin,
                method,
                path.as_str(),
                headers.into_inner(),
                body,
                limits,
            )
            .map_err(|_| {
                Failure::new(
                    Phase::RequestWrite,
                    TransmissionFact::NotStarted,
                    ErrorKind::Internal,
                )
            })?;
            self.upstream.execute(request, control).await
        })
    }
}

impl Client {
    /// Install a per-client interruption for repository tests only.
    #[must_use]
    pub fn with_faults(mut self, faults: Option<FaultPlan>) -> Self {
        self.faults = faults;
        self
    }

    #[cfg(all(test, feature = "gateway-client", feature = "gateway-server"))]
    pub(in crate::transport) fn with_fixture(self, fixture: super::test_hop::Fixture) -> Self {
        let point = match fixture {
            super::test_hop::Fixture::UpstreamConnect => Point::Connect,
            other => Point::Relay(other),
        };
        self.with_faults(Some(FaultPlan { path: None, point }))
    }

    pub(super) async fn dispatch_fixture(
        &self,
        mut parts: RequestParts,
        control: &ExchangeControl,
        pool: Option<PoolUse<'_>>,
    ) -> Result<Response, Failure> {
        let path = parts.path_and_query.as_str();
        if let Some(origin) = gateway_oauth_fixture(&parts.origin, &parts.method, path)? {
            parts.origin = origin;
            return self.dispatch(&parts, control, pool).await;
        }
        if let Some(origin) = gateway_api_fixture(&parts.origin, &parts.method, path)? {
            parts.origin = origin;
        }
        let Some(plan) = self
            .faults
            .as_ref()
            .filter(|plan| plan.path.as_deref().is_none_or(|p| p == path))
        else {
            return self.dispatch(&parts, control, pool).await;
        };
        match &plan.point {
            Point::Connect => {
                Err(
                    Failure::new(Phase::Connect, TransmissionFact::NotStarted, ErrorKind::Io)
                        .with_io_cause(&std::io::ErrorKind::ConnectionRefused.into()),
                )
            }
            Point::Hang(delay) => {
                let kind = tokio::select! {
                    () = control.cancellation().cancelled() => ErrorKind::Cancelled,
                    () = tokio::time::sleep_until(super::phase_deadline(control.deadline(), *delay)) => ErrorKind::DeadlineExceeded,
                };
                Err(Failure::new(
                    Phase::Connect,
                    TransmissionFact::NotStarted,
                    kind,
                ))
            }
            Point::Stall(delay) => {
                let mut response = self.dispatch(&parts, control, None).await?;
                let source = std::mem::replace(&mut response.body.incoming, BodySource::Closed);
                response.body.incoming = BodySource::Hooked(Box::new(DelayedBody {
                    source,
                    delay: Some(*delay),
                }));
                Ok(response)
            }
            #[cfg(all(test, feature = "gateway-client", feature = "gateway-server"))]
            Point::Relay(fixture) => fixture.upstream(self, &parts, control, pool).await,
        }
    }

    /// Repository tests only: a client sending through `upstream` that dials
    /// `logical` at `dial` instead, so a route bound to a production origin
    /// reaches a loopback fixture exactly as a relay with the same override.
    #[must_use]
    pub fn with_test_dial_override(&self, logical: Origin, dial: Origin, upstream: Client) -> Self {
        self.with_relay_hook(Arc::new(DialOverride {
            logical,
            dial,
            upstream,
        }))
    }
}

/// Lets the real gateway process drive the offline OAuth fixture without
/// changing the endpoints the provider workflows validate.
pub(super) fn gateway_oauth_fixture(
    origin: &Origin,
    method: &http::Method,
    path: &str,
) -> Result<Option<Origin>, Failure> {
    if *method != http::Method::POST
        || !matches!(
            (origin.host(), path),
            (
                "auth.openai.com",
                "/api/accounts/deviceauth/usercode" | "/api/accounts/deviceauth/token"
            ) | ("platform.claude.com", "/v1/oauth/token")
        )
    {
        return Ok(None);
    }
    loopback_fixture("PLAK_TEST_GATEWAY_OAUTH_PORT")
}

pub(super) fn gateway_api_fixture(
    origin: &Origin,
    method: &http::Method,
    path: &str,
) -> Result<Option<Origin>, Failure> {
    if *method != http::Method::POST || (origin.host(), path) != ("api.openai.com", "/v1/responses")
    {
        return Ok(None);
    }
    loopback_fixture("PLAK_TEST_GATEWAY_API_PORT")
}

fn loopback_fixture(variable: &str) -> Result<Option<Origin>, Failure> {
    let Ok(port) = std::env::var(variable) else {
        return Ok(None);
    };
    port.parse()
        .ok()
        .and_then(|port| Origin::loopback_http(IpAddr::V4(Ipv4Addr::LOCALHOST), port).ok())
        .map(Some)
        .ok_or_else(|| {
            Failure::new(
                Phase::Resolution,
                TransmissionFact::NotStarted,
                ErrorKind::Internal,
            )
        })
}
