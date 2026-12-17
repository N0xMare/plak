//! The private request path of `Client`: execution, dispatch, connect and exchange.

use std::sync::Arc;
use std::time::Instant;

use http::Request as WireRequest;
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

use crate::transport::{
    ConnectionUse, ErrorKind, ExchangeControl, Failure, Origin, Phase, Request, TransmissionFact,
    WireProtocol,
};

use super::{
    Client, RequestBody, RequestParts, Response, Sender, TaskGuard, WireStream, establish,
    request_error_kind, resolve, response_from_wire, wait_response, wait_task,
};

impl Client {
    pub(super) async fn execute_inner(
        &self,
        request: Request,
        control: ExchangeControl,
    ) -> Result<Response, Failure> {
        self.admit(&request)?;
        if control.cancellation().is_cancelled() {
            return Err(Failure::new(
                Phase::Resolution,
                TransmissionFact::NotStarted,
                ErrorKind::Cancelled,
            ));
        }
        if Instant::now() >= control.deadline() {
            return Err(Failure::new(
                Phase::Resolution,
                TransmissionFact::NotStarted,
                ErrorKind::DeadlineExceeded,
            ));
        }

        if let Some(relay) = &self.inner.relay {
            let faults = super::test_hop::relaying_faults(self);
            return relay
                .execute(&self.inner.limits, request, control, faults)
                .await;
        }
        let (origin, method, path_and_query, headers, body) = request.into_parts();
        let parts = RequestParts {
            origin,
            method,
            path_and_query,
            headers: headers.into_inner(),
            body,
        };
        #[cfg(feature = "fault-injection")]
        if self.inner.dial.is_none() {
            return self.dispatch_fixture(&parts, &control).await;
        }
        self.dispatch(&parts, &control).await
    }

    /// Validates the request; a direct exchange also refuses any custodied
    /// placeholder, unsent, so one never reaches a provider.
    fn admit(&self, request: &Request) -> Result<(), Failure> {
        request.validate(&self.inner.limits).map_err(|error| {
            Failure::new(
                Phase::RequestWrite,
                TransmissionFact::NotStarted,
                request_error_kind(&error),
            )
        })?;
        if self.inner.relay.is_some() {
            return Ok(());
        }
        refuse_custodied(request)
    }

    /// Resolves, connects and, for HTTPS, verifies TLS/ALPN for a fresh
    /// connection.
    pub(super) async fn connect_stream(
        &self,
        origin: &Origin,
        control: &ExchangeControl,
    ) -> Result<(WireStream, WireProtocol), Failure> {
        if let Some(dialer) = &self.inner.dial {
            let stream = wait_task(
                TaskGuard::new(tokio::spawn(dialer.dial())),
                control,
                self.inner.limits.connect_timeout,
                Phase::Connect,
                TransmissionFact::NotStarted,
            )
            .await?;
            return Ok((stream, WireProtocol::Http1));
        }
        let resolver = self.inner.resolver.clone();
        let policy = self.inner.address_policy;
        let target = origin.clone();
        let addresses = wait_task(
            TaskGuard::new(tokio::spawn(async move {
                resolve(resolver, &target, policy).await
            })),
            control,
            self.inner.limits.resolution_timeout,
            Phase::Resolution,
            TransmissionFact::NotStarted,
        )
        .await?;

        let connector = self.inner.connector.clone();
        let stream = wait_task(
            TaskGuard::new(tokio::spawn(async move {
                super::connect::connect(addresses, connector).await
            })),
            control,
            self.inner.limits.connect_timeout,
            Phase::Connect,
            TransmissionFact::NotStarted,
        )
        .await?;
        if origin.is_plain_http() {
            return Ok((Box::new(stream), WireProtocol::Http1));
        }

        let server_name = ServerName::try_from(origin.host().to_owned())
            .map_err(|_| Failure::new(Phase::Tls, TransmissionFact::NotStarted, ErrorKind::Tls))?;
        let tls_config = Arc::clone(&self.inner.tls_config);
        let tls_stream = wait_task(
            TaskGuard::new(tokio::spawn(async move {
                TlsConnector::from(tls_config)
                    .connect(server_name, stream)
                    .await
                    .map_err(|error| {
                        Failure::new(Phase::Tls, TransmissionFact::NotStarted, ErrorKind::Tls)
                            .with_io_cause(&error)
                    })
            })),
            control,
            self.inner.limits.tls_timeout,
            Phase::Tls,
            TransmissionFact::NotStarted,
        )
        .await?;

        let protocol = match tls_stream.get_ref().1.alpn_protocol() {
            Some(b"h2") => WireProtocol::Http2,
            Some(b"http/1.1") | None => WireProtocol::Http1,
            Some(_) => {
                return Err(Failure::new(
                    Phase::Tls,
                    TransmissionFact::NotStarted,
                    ErrorKind::Tls,
                ));
            }
        };
        Ok((Box::new(tls_stream), protocol))
    }

    pub(super) async fn dispatch(
        &self,
        parts: &RequestParts,
        control: &ExchangeControl,
    ) -> Result<Response, Failure> {
        let (stream, protocol) = self
            .connect_stream(&parts.origin, control)
            .await
            .map_err(|e| e.with_connection_use(ConnectionUse::Fresh))?;
        let progress = parts.progress(protocol);
        let wire_progress = Arc::clone(&progress);
        let limits = self.inner.limits.clone();
        let mut connection = wait_task(
            TaskGuard::new(tokio::spawn(async move {
                establish(stream, protocol, &limits, wire_progress).await
            })),
            control,
            self.inner.limits.tls_timeout,
            Phase::Tls,
            TransmissionFact::NotStarted,
        )
        .await
        .map_err(|failure| {
            failure
                .with_wire_protocol(protocol)
                .with_connection_use(ConnectionUse::Fresh)
        })?;
        let failed = |failure: Failure| {
            progress
                .diagnose_failure(failure)
                .with_wire_protocol(protocol)
                .with_connection_use(ConnectionUse::Fresh)
        };
        let limits = &self.inner.limits;
        if protocol == WireProtocol::Http2 && parts.body.is_empty() {
            progress.mark_complete();
        }
        let mut wire_request =
            WireRequest::new(RequestBody::new(parts.body.clone(), Arc::clone(&progress)));
        *wire_request.method_mut() = parts.method.clone();
        *wire_request.headers_mut() = parts.headers.clone();
        let sent = match connection.sender.take() {
            Some(Sender::Http1(mut sender)) => {
                *wire_request.uri_mut() = parts.http1_target().map_err(failed)?;
                let host = parts.host_header().map_err(failed)?;
                wire_request.headers_mut().insert(http::header::HOST, host);
                wait_response(
                    sender.send_request(wire_request),
                    connection,
                    Arc::clone(&progress),
                    control,
                    limits,
                )
                .await
            }
            Some(Sender::Http2(mut sender)) => {
                *wire_request.uri_mut() = parts.http2_target().map_err(failed)?;
                wait_response(
                    sender.send_request(wire_request),
                    connection,
                    Arc::clone(&progress),
                    control,
                    limits,
                )
                .await
                .map(|(response, mut connection)| {
                    // Hyper's H2 dispatch future ends when its sender drops,
                    // even while executor-owned tasks still carry the
                    // response stream.
                    connection.sender = Some(Sender::Http2(sender));
                    (response, connection)
                })
            }
            None => Err(Failure::new(
                Phase::RequestWrite,
                TransmissionFact::NotStarted,
                ErrorKind::Internal,
            )),
        };
        let (wire_response, connection) = sent.map_err(failed)?;
        let mut response = response_from_wire(
            wire_response,
            connection,
            control.clone(),
            protocol,
            Some(ConnectionUse::Fresh),
            limits,
        )
        .await
        .map_err(failed)?;
        response.body.request_progress = Some(progress);
        Ok(response)
    }
}

/// A custodied placeholder is filled only by a credential gateway.
fn refuse_custodied(request: &Request) -> Result<(), Failure> {
    if request
        .headers()
        .iter()
        .any(|(_, value)| crate::transport::custodied::is_placeholder(value.as_bytes()))
    {
        return Err(Failure::new(
            Phase::RequestWrite,
            TransmissionFact::NotStarted,
            ErrorKind::Internal,
        )
        .with_cause("custodied_placeholder"));
    }
    Ok(())
}
