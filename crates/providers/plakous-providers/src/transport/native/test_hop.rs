//! Fixtures confined to gateway unit tests. The relay still decodes actual
//! gateway envelopes and runs its normal send and response handling.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::hooks::{FrameSource, HookFuture, hooked_response};
use super::test_dial::Point;
use super::{BodySource, Client, PoolUse, RequestParts, Response};
use crate::gateway::protocol::refusal::{GatewayRefusal, RefusalBody};
use crate::gateway::protocol::{ERROR_HEADER, call};
use crate::transport::{
    Bytes, ErrorKind, ExchangeControl, Failure, HeaderMap, HeaderValue, Limits, Phase, StatusCode,
    TransmissionFact,
};

pub(in crate::transport) type HopFaults = Option<Fixture>;

#[derive(Clone, Debug)]
pub(in crate::transport) enum Fixture {
    UpstreamConnect,
    Throttle(&'static str, HeaderValue),
    UpstreamReset {
        remaining: Arc<AtomicUsize>,
        after_bytes: usize,
    },
    Connect,
    WriteReset,
    Refusal(GatewayRefusal),
    Unmarked,
    BeforeHead,
    AfterHead,
    Reset(usize),
}

impl Fixture {
    pub(super) async fn upstream(
        &self,
        client: &Client,
        parts: &RequestParts,
        control: &ExchangeControl,
        pool: Option<PoolUse<'_>>,
    ) -> Result<Response, Failure> {
        match self {
            Self::Throttle(host, delay) if *host == parts.origin.host() => {
                let mut headers = HeaderMap::new();
                headers.insert(http::header::RETRY_AFTER, delay.clone());
                hooked_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    headers,
                    Box::new(Frames::Reply(None)),
                    control.clone(),
                    client.limits(),
                )
            }
            Self::UpstreamReset {
                remaining,
                after_bytes,
            } if remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                == Ok(1) =>
            {
                let response = client.dispatch(parts, control, pool).await?;
                Ok(cut(response, *after_bytes))
            }
            _ => client.dispatch(parts, control, pool).await,
        }
    }
}

pub(in crate::transport) enum BeforeSend {
    Fail(Failure),
    Answer(Box<Response>),
    Send,
}

pub(in crate::transport) struct Selection(HopFaults, BeforeSend);

pub(in crate::transport) fn relaying_faults(client: &Client) -> HopFaults {
    match &client.faults.as_ref()?.point {
        Point::Relay(fixture) => Some(fixture.clone()),
        _ => None,
    }
}

#[allow(clippy::unused_async, reason = "the gateway hook awaits its selection")]
pub(in crate::transport) async fn select(
    faults: &HopFaults,
    _host: &str,
    _path: &str,
    control: &ExchangeControl,
    limits: &Limits,
) -> Result<Selection, Failure> {
    let reply = |status, headers, body| {
        hooked_response(
            status,
            headers,
            Box::new(Frames::Reply(body)),
            control.clone(),
            limits,
        )
        .map(|answer| BeforeSend::Answer(Box::new(answer)))
    };
    let action = match faults {
        Some(Fixture::Connect) => BeforeSend::Fail(Failure::new(
            Phase::Connect,
            TransmissionFact::NotStarted,
            ErrorKind::Io,
        )),
        Some(Fixture::WriteReset) => BeforeSend::Fail(Failure::new(
            Phase::RequestWriteOrResponseHead,
            TransmissionFact::RequestIncomplete,
            ErrorKind::Protocol,
        )),
        Some(Fixture::Unmarked) => reply(StatusCode::SERVICE_UNAVAILABLE, HeaderMap::new(), None)?,
        Some(Fixture::Refusal(refusal)) => {
            let mut headers = HeaderMap::new();
            headers.insert(ERROR_HEADER, HeaderValue::from_static(refusal.code()));
            let invalid = |_| {
                Failure::new(
                    Phase::RequestWrite,
                    TransmissionFact::NotStarted,
                    ErrorKind::Internal,
                )
            };
            let body = call::encode(&RefusalBody {
                gateway_error: refusal.clone(),
            })
            .map_err(invalid)?;
            let status = StatusCode::from_u16(refusal.http_status())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            reply(status, headers, Some(body.into()))?
        }
        _ => BeforeSend::Send,
    };
    Ok(Selection(faults.clone(), action))
}

pub(in crate::transport) fn before_send(fault: &mut Selection) -> BeforeSend {
    std::mem::replace(&mut fault.1, BeforeSend::Send)
}

pub(in crate::transport) fn lost_before_head(fault: &Selection) -> bool {
    matches!(fault.0, Some(Fixture::BeforeHead))
}

pub(in crate::transport) fn cut_after_head(fault: &Selection) -> bool {
    matches!(fault.0, Some(Fixture::AfterHead))
}

pub(in crate::transport) fn relayed(mut fault: Selection, response: Response) -> Response {
    match fault.0.take() {
        Some(Fixture::Reset(n)) => cut(response, n),
        _ => response,
    }
}

enum Frames {
    Reply(Option<Bytes>),
    Reset(BodySource, usize),
}

fn cut(mut response: Response, at: usize) -> Response {
    response.body.reuse = None;
    let source = std::mem::replace(&mut response.body.incoming, BodySource::Closed);
    response.body.incoming = BodySource::Hooked(Box::new(Frames::Reset(source, at)));
    response
}

impl FrameSource for Frames {
    fn requires_end(&self) -> bool {
        false
    }
    fn cancel(&mut self) -> HookFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
    fn frame(&mut self) -> HookFuture<'_, Option<Result<http_body::Frame<Bytes>, ErrorKind>>> {
        Box::pin(async move {
            let (source, left) = match self {
                Self::Reply(body) => return body.take().map(|b| Ok(http_body::Frame::data(b))),
                Self::Reset(_, 0) => return Some(Err(ErrorKind::Protocol)),
                Self::Reset(source, left) => (source, left),
            };
            let Ok(mut frame) = source.frame().await? else {
                return Some(Err(ErrorKind::Protocol));
            };
            if let Some(data) = frame.data_mut() {
                data.truncate(*left);
                *left -= data.len();
            }
            Some(Ok(frame))
        })
    }
}
