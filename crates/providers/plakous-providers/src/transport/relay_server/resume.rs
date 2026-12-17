use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::RelayOutcome;
use super::journal::{self, Journal, Producer, Reader};
use super::{
    Bytes, CancellationToken, Duration, Endpoint, GatewayRefusal, GatewayService, HeaderMap,
    HeaderValue, Instant, MAX_RELAY_DURATION, Peer, Reply, ServerInner, StatusCode, UuidText,
    bytes_reply, call, cut_signal, frames_reply, mpsc, unix_ms,
};
use crate::gateway::protocol::PROTOCOL_VERSION;
use crate::gateway::protocol::resume::{
    Attach, CURSOR_HEADER, Reserve, TRANSMISSION_HEADER, Transmission,
};
use http_body_util::BodyExt as _;

pub(super) fn key_digest(key: Option<&HeaderValue>) -> journal::Key {
    key.map(|key| Sha256::digest(key.as_bytes()).into())
}

pub(super) fn transmission(
    headers: &HeaderMap,
    version: u16,
) -> Result<Option<Transmission>, GatewayRefusal> {
    let mut values = headers.get_all(TRANSMISSION_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if version != PROTOCOL_VERSION || values.next().is_some() {
        return Err(journal::refused());
    }
    let (instance, id) = value
        .to_str()
        .ok()
        .and_then(|value| value.split_once('.'))
        .ok_or_else(journal::refused)?;
    Ok(Some(Transmission {
        instance: UuidText::new(instance).map_err(|_| journal::refused())?,
        id: UuidText::new(id).map_err(|_| journal::refused())?,
    }))
}

pub(super) fn absolute_deadline(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms.saturating_sub(unix_ms())).min(MAX_RELAY_DURATION)
}

impl<S: GatewayService> ServerInner<S> {
    pub(super) fn journal(
        &self,
        id: &Transmission,
        principal: &S::Principal,
        key: journal::Key,
    ) -> Result<Arc<Journal>, GatewayRefusal> {
        if id.instance != self.instance {
            return Err(journal::refused());
        }
        let journal = journal::lock(&self.records)
            .get(&id.id)
            .cloned()
            .ok_or_else(journal::refused)?;
        let caller = self
            .service
            .relay_caller(principal, &journal.scope.account)
            .map_err(|_| journal::refused())?;
        if !journal.authorized(&caller, key) {
            return Err(journal::refused());
        }
        Ok(journal)
    }

    pub(super) async fn delivery_control(
        &self,
        endpoint: Endpoint,
        peer: &Peer,
        key: Option<&HeaderValue>,
        body: &[u8],
        try_only: bool,
    ) -> Result<Reply, GatewayRefusal> {
        let authenticate = || {
            self.service
                .authenticate_control(peer, key.map(HeaderValue::as_bytes))
                .map_err(|_| journal::refused())
        };
        let principal = authenticate()?;
        let key = key_digest(key);
        match endpoint {
            Endpoint::Reserve => {
                let scope: Reserve = call::decode(body).map_err(|_| journal::refused())?;
                let remaining =
                    Duration::from_millis(scope.deadline_unix_ms.saturating_sub(unix_ms()));
                if self.draining.is_cancelled() || remaining.is_zero() {
                    return Err(journal::refused());
                }
                let caller = self.service.relay_caller(&principal, &scope.account)?;
                let cut = CancellationToken::new();
                let guard =
                    self.service
                        .watch_relay_cut(&principal, &scope.account, cut.clone())?;
                let service = self.service.clone();
                let audit_caller = caller.clone();
                let account = scope.account.clone();
                let operation = scope.operation.clone();
                let attempt = scope.attempt;
                json_reply(&Journal::reserve(
                    &self.records,
                    &self.instance,
                    scope,
                    caller,
                    key,
                    cut,
                    guard,
                    remaining,
                    Box::new(move |event| {
                        service.audit_delivery(
                            &audit_caller,
                            &account,
                            (&operation, attempt),
                            event,
                        );
                    }),
                )?)
            }
            Endpoint::Attach => {
                let attach: Attach = call::decode(body).map_err(|_| journal::refused())?;
                let journal = self.journal(&attach.transmission, &principal, key)?;
                if self.draining.is_cancelled() {
                    return Err(journal::refused());
                }
                if !try_only {
                    tokio::select! {
                        biased;
                        () = self.draining.cancelled() => return Err(journal::refused()),
                        ready = journal.wait_claim(attach.cursor) => ready?,
                    }
                }
                let current = authenticate()?;
                let reader = self
                    .journal(&attach.transmission, &current, key)?
                    .attach(attach.cursor)?;
                Ok(reader_reply(reader, Some(attach.cursor)))
            }
            Endpoint::Cancel => {
                let id: Transmission = call::decode(body).map_err(|_| journal::refused())?;
                json_reply(&self.journal(&id, &principal, key)?.cancel(try_only)?)
            }
            _ => Err(GatewayRefusal::EnvelopeInvalid {}),
        }
    }
}

fn json_reply(value: &impl serde::Serialize) -> Result<Reply, GatewayRefusal> {
    let encoded = call::encode(value).map_err(|_| GatewayRefusal::Internal {})?;
    Ok(bytes_reply(StatusCode::OK, "application/json", encoded))
}

#[derive(Clone)]
pub(super) struct Delivery(pub(super) Arc<Journal>);

pub(super) fn reader_reply(reader: Reader, cursor: Option<u64>) -> Reply {
    let delivery = Delivery(reader.journal.clone());
    let stream = futures_util::stream::unfold(reader, |mut reader| async move {
        let bytes = reader.next().await?;
        Some((Ok(http_body::Frame::data(bytes)), reader))
    });
    let mut reply = frames_reply(http_body_util::StreamBody::new(stream).boxed_unsync());
    reply.extensions_mut().insert(delivery);
    reply
        .headers_mut()
        .insert(http::header::CONNECTION, HeaderValue::from_static("close"));
    if let Some(cursor) = cursor {
        reply
            .headers_mut()
            .insert(CURSOR_HEADER, HeaderValue::from(cursor));
    }
    reply
}

/// The longest a live caller may hold one frame unread.
pub(super) const BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum Sink {
    Channel(mpsc::Sender<Bytes>),
    Journal(Producer),
}

impl Sink {
    pub(super) fn owner_cancelled(&self) -> bool {
        matches!(self, Self::Journal(producer) if producer.0.cancel.is_cancelled())
    }

    pub(super) fn interrupted(&self, cut: Option<&CancellationToken>) -> Option<RelayOutcome> {
        if cut.is_some_and(CancellationToken::is_cancelled)
            || matches!(self, Self::Journal(producer) if producer.0.cut.is_cancelled())
        {
            Some(RelayOutcome::Cut)
        } else if self.owner_cancelled() {
            Some(RelayOutcome::Cancelled)
        } else {
            None
        }
    }

    pub(super) async fn closed(&self) {
        match self {
            Self::Channel(sender) => sender.closed().await,
            Self::Journal(_) => std::future::pending().await,
        }
    }

    pub(super) async fn stopped(&self, cut: Option<&CancellationToken>) {
        match self {
            Self::Channel(_) => cut_signal(cut).await,
            Self::Journal(producer) => {
                tokio::select! {
                    () = cut_signal(cut) => {},
                    () = producer.0.cut.cancelled() => {},
                    () = producer.0.cancel.cancelled() => {},
                }
            }
        }
    }

    /// Sends one frame. A connected caller that stops reading cannot pin
    /// the relay's account slot: a cut ends the wait, a stall past
    /// [`BACKPRESSURE_TIMEOUT`] fails it, and the `End` after a cut is only
    /// offered, never awaited.
    pub(super) async fn send(
        &self,
        bytes: Bytes,
        terminal: bool,
        cut: Option<&CancellationToken>,
    ) -> Result<(), ()> {
        match self {
            Self::Channel(sender) if cut.is_some_and(CancellationToken::is_cancelled) => {
                if terminal {
                    sender.try_send(bytes).map_err(|_| ())
                } else {
                    Err(())
                }
            }
            Self::Channel(sender) => tokio::select! {
                biased;
                () = cut_signal(cut) => Err(()),
                sent = tokio::time::timeout(BACKPRESSURE_TIMEOUT, sender.send(bytes)) => {
                    sent.map_err(|_| ())?.map_err(|_| ())
                }
            },
            Self::Journal(producer) => producer.append(bytes, terminal),
        }
    }
}
