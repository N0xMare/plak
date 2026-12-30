use super::RelayCallError;
use super::{
    Answer, Bytes, Carrier, Duration, ErrorKind, ExchangeControl, Failure, HeaderMap, HeaderName,
    HeaderValue, HopResponse, Instant, Limits, Method, Origin, RelayClient, RelayEnvelope,
    RelayResponse, Request, SUPPORTED_VERSIONS, StatusCode, answer, call, call_failure,
    deadline_unix_ms, framed_response, hop_limits, lost, read_all, refusal_cause, refusal_code,
    unsent,
};
use crate::gateway::protocol::Endpoint;
use crate::gateway::protocol::resume::{
    Attach, CURSOR_HEADER, Cancelled, RelayTransmission, Reserve, TRANSMISSION_HEADER, Transmission,
};

const LIVE_BOUND: Duration = Duration::from_secs(20 * 60);
const CANCEL_BOUND: Duration = Duration::from_secs(2);
const ATTACHMENTS: u8 = 3;
const ATTACH_BACKOFF: Duration = Duration::from_millis(25);

pub(super) struct Live {
    id: Transmission,
    /// The version the transmission was reserved at. Its later controls use
    /// the same one, also after either end was updated.
    version: u16,
    hop: Carrier,
    headers: HeaderMap,
    control: ExchangeControl,
    deadline: Instant,
    remaining: u8,
    cold: bool,
}

impl RelayClient {
    /// Attaches exactly once from zero with a fresh frame decoder. This
    /// operation cannot reserve or send another upstream request.
    ///
    /// # Errors
    /// Returns ambiguous evidence for a missing or unusable journal, or the
    /// exact measured failure carried by a validated upstream End.
    pub async fn attach_transmission(
        &self,
        locator: &RelayTransmission,
        limits: &Limits,
        control: ExchangeControl,
    ) -> Result<RelayResponse, Failure> {
        let mut live = self.reopen(locator, limits, &control)?;
        let response = live.attach_inner(0, false).await.map_err(|refused| {
            if refused {
                return lost(ErrorKind::InvalidResponse).with_cause("gateway_attach_refused");
            }
            lost(ErrorKind::InvalidResponse).with_cause("gateway_attach_unavailable")
        })?;
        let control = live.control.clone();
        match answer(Ok(response), limits, &control, false, Some(live)).await? {
            Answer::Relayed(response) => Ok(response),
            Answer::Refused(_) => Err(lost(ErrorKind::InvalidResponse)),
        }
    }

    /// Attempts to cancel the exact recorded transmission using current
    /// caller authority. Only `Some(Cancelled::NotStarted)` proves non-dispatch.
    pub async fn cancel_transmission(
        &self,
        locator: &RelayTransmission,
        limits: &Limits,
        control: ExchangeControl,
    ) -> Option<Cancelled> {
        let live = self.reopen(locator, limits, &control).ok()?;
        let control = ExchangeControl::with_cancellation(
            live.control.deadline().min(Instant::now() + CANCEL_BOUND),
            live.control.cancellation().clone(),
        );
        live.cancel_with(control).await
    }

    fn reopen(
        &self,
        locator: &RelayTransmission,
        limits: &Limits,
        control: &ExchangeControl,
    ) -> Result<Live, Failure> {
        let expired = || lost(ErrorKind::DeadlineExceeded);
        let now = deadline_unix_ms(Instant::now()).ok_or_else(expired)?;
        let remaining = locator
            .deadline_unix_ms
            .checked_sub(now)
            .ok_or_else(expired)?;
        if remaining == 0 {
            return Err(expired());
        }
        let remaining = Duration::from_millis(remaining);
        if !SUPPORTED_VERSIONS.contains(&locator.protocol) || remaining > LIVE_BOUND {
            return Err(lost(ErrorKind::Protocol));
        }
        let deadline = (Instant::now() + remaining).min(control.deadline());
        let control = ExchangeControl::with_cancellation(deadline, control.cancellation().clone());
        let hop = self
            .hop
            .with_limits(hop_limits(limits))
            .map_err(|_| lost(ErrorKind::Internal))?;
        let mut headers = self.headers(Some("application/json"));
        headers.insert(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static("wait=0"),
        );
        Ok(Live {
            id: locator.transmission.clone(),
            version: locator.protocol,
            hop,
            headers,
            control,
            deadline,
            remaining: ATTACHMENTS,
            cold: true,
        })
    }

    pub(super) async fn reserve(
        &self,
        hop: &Carrier,
        version: u16,
        envelope: &RelayEnvelope,
        control: &ExchangeControl,
    ) -> Result<(Live, RelayTransmission), Failure> {
        let deadline = (Instant::now() + LIVE_BOUND).min(
            control
                .body_deadline()
                .unwrap_or_else(|| Instant::now() + LIVE_BOUND),
        );
        let request = Reserve {
            account: envelope.account.clone(),
            operation: envelope.operation.clone(),
            attempt: envelope.attempt,
            relay_scope: crate::transport::gateway_wire::relay_scope(envelope),
            deadline_unix_ms: deadline_unix_ms(deadline)
                .ok_or_else(|| unsent(ErrorKind::Internal, "gateway_reservation"))?,
        };
        let body = call::encode(&request)
            .map_err(|_| unsent(ErrorKind::Internal, "gateway_reservation"))?;
        let reply = self
            .send(
                Method::POST,
                &Endpoint::Reserve.path(version),
                Some("application/json"),
                body,
                control,
            )
            .await
            .map_err(|error| {
                let failure = call_failure(&error);
                let cause = match &error {
                    RelayCallError::Refused(refusal) => refusal_cause(refusal),
                    _ => "gateway_reservation",
                };
                Failure::new(
                    failure.phase(),
                    super::TransmissionFact::NotStarted,
                    failure.kind(),
                )
                .with_cause(cause)
            })?;
        let id: Transmission = call::decode(&reply)
            .map_err(|_| unsent(ErrorKind::InvalidResponse, "gateway_reservation"))?;
        let locator = RelayTransmission {
            protocol: version,
            transmission: id.clone(),
            account: envelope.account.clone(),
            expected: envelope.expected.clone(),
            operation: envelope.operation.clone(),
            attempt: envelope.attempt,
            deadline_unix_ms: request.deadline_unix_ms,
        };
        Ok((
            Live {
                id,
                version,
                hop: hop.clone(),
                headers: self.headers(Some("application/json")),
                control: control.clone(),
                deadline,
                remaining: ATTACHMENTS,
                cold: false,
            },
            locator,
        ))
    }
}

impl Live {
    pub(super) fn mark(&self, headers: &mut HeaderMap) -> Result<(), Failure> {
        let mut value = HeaderValue::from_str(&format!(
            "{}.{}",
            self.id.instance.as_str(),
            self.id.id.as_str()
        ))
        .map_err(|_| unsent(ErrorKind::Internal, "gateway_reservation"))?;
        value.set_sensitive(true);
        headers.insert(TRANSMISSION_HEADER, value);
        Ok(())
    }

    fn request(&self, endpoint: Endpoint, value: &impl serde::Serialize) -> Option<Request> {
        let body = call::encode(value).ok()?;
        Request::new(
            Origin::gateway(),
            Method::POST,
            &endpoint.path(self.version),
            self.headers.clone(),
            Bytes::from(body),
            self.hop.limits(),
        )
        .ok()
    }

    pub(super) async fn attach(&mut self, cursor: u64, after_head: bool) -> Option<HopResponse> {
        self.attach_inner(cursor, after_head).await.ok()
    }

    async fn attach_inner(&mut self, cursor: u64, after_head: bool) -> Result<HopResponse, bool> {
        let deadline = if after_head {
            self.deadline
                .min(Instant::now() + self.hop.limits().response_body_timeout)
        } else {
            self.deadline.min(self.control.deadline())
        };
        while self.remaining > 0
            && Instant::now() < deadline
            && !self.control.cancellation().is_cancelled()
        {
            if self.remaining != ATTACHMENTS {
                let delay = ATTACH_BACKOFF.min(deadline.saturating_duration_since(Instant::now()));
                #[cfg(not(target_arch = "wasm32"))]
                let sleep = tokio::time::sleep(delay);
                #[cfg(target_arch = "wasm32")]
                let sleep = plakous_model::local_runtime::sleep(delay);
                tokio::select! {
                    biased;
                    () = self.control.cancellation().cancelled() => return Err(false),
                    () = sleep => {}
                }
                if Instant::now() >= deadline {
                    return Err(false);
                }
            }
            self.remaining -= 1;
            let request = self
                .request(
                    Endpoint::Attach,
                    &Attach {
                        transmission: self.id.clone(),
                        cursor,
                    },
                )
                .ok_or(false)?;
            let control = ExchangeControl::streaming(deadline, self.control.cancellation().clone())
                .with_body_deadline(Some(self.deadline));
            let Ok(response) = self.hop.execute(request, control).await else {
                continue;
            };
            if framed_response(&response)
                && response
                    .headers
                    .get(&HeaderName::from_static(CURSOR_HEADER))
                    .and_then(|value| value.to_str().ok())
                    == Some(cursor.to_string().as_str())
            {
                return Ok(response);
            }
            let refused = refusal_code(&response.headers).as_deref() == Some("scope_denied");
            response.body.close().await;
            return Err(refused);
        }
        Err(false)
    }

    pub(super) async fn cancel(self) -> Option<Cancelled> {
        if self.cold {
            return None;
        }
        // The owner's cancellation token is already cancelled. The
        // independent control request has its own short deadline.
        self.cancel_with(ExchangeControl::new(Instant::now() + CANCEL_BOUND))
            .await
    }

    async fn cancel_with(self, control: ExchangeControl) -> Option<Cancelled> {
        let request = self.request(Endpoint::Cancel, &self.id)?;
        let response = self.hop.execute(request, control).await.ok()?;
        if response.status != StatusCode::OK
            || refusal_code(&response.headers).is_some()
            || response
                .headers
                .get(&http::header::CONTENT_TYPE)
                .is_none_or(|value| value.as_bytes() != b"application/json")
        {
            return None;
        }
        let body = read_all(response.body, call::MAX_CALL_BYTES).await.ok()??;
        call::decode(&body).ok()
    }

    pub(super) async fn cancel_head(self, failure: Failure) -> Failure {
        if matches!(self.cancel().await, Some(Cancelled::NotStarted)) {
            unsent(ErrorKind::Cancelled, "gateway_cancelled_unclaimed")
        } else {
            failure
        }
    }
}
