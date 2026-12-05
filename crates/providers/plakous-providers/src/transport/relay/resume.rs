use super::RelayCallError;
use super::{
    Bytes, Carrier, Duration, ErrorKind, ExchangeControl, Failure, HeaderMap, HeaderName,
    HeaderValue, HopResponse, Instant, Method, Origin, RelayClient, RelayEnvelope, Request,
    StatusCode, call, call_failure, deadline_unix_ms, framed_response, read_all, refusal_cause,
    refusal_code, unsent,
};
use crate::gateway::protocol::Endpoint;
use crate::gateway::protocol::PROTOCOL_VERSION;
use crate::gateway::protocol::resume::{
    Attach, CURSOR_HEADER, Cancelled, Reserve, TRANSMISSION_HEADER, Transmission,
};

const LIVE_BOUND: Duration = Duration::from_secs(20 * 60);
const CANCEL_BOUND: Duration = Duration::from_secs(2);
const ATTACHMENTS: u8 = 3;
const ATTACH_BACKOFF: Duration = Duration::from_millis(25);

pub(super) struct Live {
    id: Transmission,
    hop: Carrier,
    headers: HeaderMap,
    control: ExchangeControl,
    deadline: Instant,
    remaining: u8,
}

impl RelayClient {
    pub(super) async fn reserve(
        &self,
        hop: &Carrier,
        envelope: &RelayEnvelope,
        control: &ExchangeControl,
    ) -> Result<Live, Failure> {
        let deadline = (Instant::now() + LIVE_BOUND).min(
            control
                .relay_deadline()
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
                &Endpoint::Reserve.path(PROTOCOL_VERSION),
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
        Ok(Live {
            id,
            hop: hop.clone(),
            headers: self.headers(Some("application/json")),
            control: control.clone(),
            deadline,
            remaining: ATTACHMENTS,
        })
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
            &endpoint.path(PROTOCOL_VERSION),
            self.headers.clone(),
            Bytes::from(body),
            self.hop.limits(),
        )
        .ok()
    }

    pub(super) async fn attach(&mut self, cursor: u64, after_head: bool) -> Option<HopResponse> {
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
                    () = self.control.cancellation().cancelled() => return None,
                    () = sleep => {}
                }
                if Instant::now() >= deadline {
                    return None;
                }
            }
            self.remaining -= 1;
            let request = self.request(
                Endpoint::Attach,
                &Attach {
                    transmission: self.id.clone(),
                    cursor,
                },
            )?;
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
                return Some(response);
            }
            return None;
        }
        None
    }

    pub(super) async fn cancel(self) -> Option<Cancelled> {
        let request = self.request(Endpoint::Cancel, &self.id)?;
        // The owner's cancellation token is already cancelled. The
        // independent control request has its own short deadline.
        let response = self
            .hop
            .execute(request, ExchangeControl::new(Instant::now() + CANCEL_BOUND))
            .await
            .ok()?;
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
