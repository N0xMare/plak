use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use rustls::pki_types::ServerName;
use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use zeroize::Zeroizing;

use super::policy::{CHUNK, CREDIT, IDLE, READ, READY, RECEIPT, WINDOW};
use super::readings::Load;
use super::{Relay, Role, failed};

const PROBE: &str = "edge-probe-v1";
const OPEN: &str = "edge-open-v2:";
/// A primary leg's machine load, sent only to a relay that asks for it with
/// a `plak-runner-load` header on the upgrade: an older relay closes a leg
/// on text it does not know. `2` asks for the machine's readings too; any
/// other value takes only the brief load.
const LOAD: &str = "edge-load-v1:";
const KEEPALIVE: Duration = Duration::from_secs(15);
const DEAD: Duration = Duration::from_secs(45);
const IO_WAIT: Duration = Duration::from_secs(10);

enum RelayStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for RelayStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RelayStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

type Socket = WebSocketStream<RelayStream>;

#[derive(Debug)]
struct Refusal(StatusCode);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self.0.as_u16() {
            401 | 403 => "Access or relay admission denied",
            404 => "relay route or WebSocket upgrade not accepted",
            409 => "host leg occupied",
            429 => "relay rate limited",
            _ => "WebSocket upgrade refused",
        };
        write!(f, "relay HTTP {}: {reason}", self.0.as_u16())
    }
}

impl std::error::Error for Refusal {}

/// A one-line diagnostic for an edge failure, never a credential.
pub fn diagnostic(error: &io::Error) -> String {
    error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<Refusal>())
        .map_or_else(
            || "transport failed or closed".to_owned(),
            ToString::to_string,
        )
}

fn upgrade_error(error: WebSocketError) -> io::Error {
    if let WebSocketError::Http(response) = error {
        return io::Error::other(Refusal(response.status()));
    }
    failed()
}

/// Where a runner leg reports hosted channels the relay asks it to dial.
pub(super) type ChannelRequests = mpsc::Sender<String>;

/// A hosted channel ID from an open request: a lowercase UUID.
fn channel_id(text: &str) -> Option<String> {
    let id = text.strip_prefix(OPEN)?;
    (id.len() == 36
        && uuid::Uuid::parse_str(id).is_ok()
        && id
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_digit() || byte.is_ascii_lowercase()))
    .then(|| id.to_owned())
}

/// Opens a leg. A runner's primary leg forwards hosted channel requests to
/// `channels` and, while it waits for them, sends each new `load` sample to a
/// relay that asks for it; a runner channel leg names the `channel` it
/// answers.
pub(super) async fn open_leg(
    url: &Relay,
    role: Role,
    token: &[u8],
    no_replace: bool,
    channel: Option<&str>,
    channels: Option<ChannelRequests>,
    load: Option<watch::Receiver<Option<Load>>>,
) -> io::Result<(DuplexStream, impl Future<Output = io::Result<()>> + use<>)> {
    // A primary leg declares its uplink's channel cap, the capacity of its
    // request queue, so the relay refuses hosted legs past it at once.
    let cap = channels.as_ref().map(mpsc::Sender::max_capacity);
    let (mut socket, wanted) = timeout(IO_WAIT, dial(url, role, token, no_replace, channel, cap))
        .await
        .map_err(|_| failed())??;
    let mut load = load.zip(wanted);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut probe = tokio::time::interval(KEEPALIVE);
    probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if heard.elapsed() >= DEAD {
                    return Err(failed());
                }
            }
            _ = probe.tick() => {
                timeout(IO_WAIT, socket.send(Message::Text(PROBE.into())))
                    .await.map_err(|_| failed())?.map_err(|_| failed())?;
            }
            sample = next_sample(&mut load) => {
                timeout(IO_WAIT, socket.send(Message::Text(format!("{LOAD}{sample}").into())))
                    .await.map_err(|_| failed())?.map_err(|_| failed())?;
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) if text == READY => break,
                Some(Ok(Message::Text(text))) if text == IDLE => heard = Instant::now(),
                Some(Ok(Message::Text(text))) if channels.is_some() && channel_id(&text).is_some() => {
                    heard = Instant::now();
                    if let (Some(channels), Some(id)) = (&channels, channel_id(&text)) {
                        // A relay that knows the declared cap never fills the
                        // queue; behind an older one a full queue drops the
                        // request and the hosted side times out.
                        let _ = channels.try_send(id);
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return Err(failed()),
            }
        }
    }
    let (local, wire) = tokio::io::duplex(2 * CHUNK);
    Ok((local, bridge(socket, wire, probe, channels)))
}

/// What the relay asks a primary leg to report.
#[derive(Clone, Copy)]
enum Wanted {
    Load,
    Readings,
}

/// The next load sample, or never without a sampler or a relay that asks.
async fn next_sample(load: &mut Option<(watch::Receiver<Option<Load>>, Wanted)>) -> String {
    let Some((receiver, wanted)) = load else {
        return std::future::pending().await;
    };
    loop {
        if receiver.changed().await.is_err() {
            return std::future::pending().await;
        }
        if let Some(sample) = receiver.borrow_and_update().clone() {
            return match wanted {
                Wanted::Load => sample.brief,
                Wanted::Readings => sample.full,
            };
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "in-process relay fixtures")]
mod tests;

pub(super) async fn revoked(
    mut tick: tokio::time::Interval,
    allowed: impl Fn() -> bool + Clone + Send + 'static,
) {
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if !tokio::task::spawn_blocking(allowed.clone())
            .await
            .unwrap_or(false)
        {
            break;
        }
    }
}

pub(super) fn auth_headers(token: &[u8]) -> io::Result<Vec<(&'static str, HeaderValue)>> {
    let text = std::str::from_utf8(token).map_err(|_| failed())?;
    let trimmed = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if trimmed.is_empty() {
        return Err(failed());
    }
    let lines: Vec<&str> = trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let check_graphic = |value: &str| {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(failed());
        }
        Ok(())
    };
    let sensitive = |value: &str| -> io::Result<HeaderValue> {
        // HTTP header types cannot zeroize. Keep the sensitive copies in the
        // request consumed by the handshake, and never retain its response.
        let mut header = HeaderValue::from_str(value).map_err(|_| failed())?;
        header.set_sensitive(true);
        Ok(header)
    };
    match lines.as_slice() {
        [bearer] => {
            check_graphic(bearer)?;
            let value = Zeroizing::new(format!("Bearer {bearer}"));
            Ok(vec![("authorization", sensitive(&value)?)])
        }
        [id, secret] => {
            check_graphic(id)?;
            check_graphic(secret)?;
            Ok(vec![
                ("cf-access-client-id", sensitive(id)?),
                ("cf-access-client-secret", sensitive(secret)?),
            ])
        }
        _ => Err(failed()),
    }
}

async fn dial(
    relay: &Relay,
    role: Role,
    token: &[u8],
    no_replace: bool,
    channel: Option<&str>,
    cap: Option<usize>,
) -> io::Result<(Socket, Option<Wanted>)> {
    let host = relay
        .url
        .host_str()
        .ok_or_else(failed)?
        .trim_matches(['[', ']']);
    let port = relay.url.port_or_known_default().ok_or_else(failed)?;
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|_| failed())?;
    tcp.set_nodelay(true).map_err(|_| failed())?;
    let stream = if relay.is_plaintext_loopback() {
        RelayStream::Plain(tcp)
    } else if relay.url.scheme() == "wss" {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| failed())?
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth();
        let name = ServerName::try_from(host.to_owned()).map_err(|_| failed())?;
        let tls = TlsConnector::from(Arc::new(tls))
            .connect(name, tcp)
            .await
            .map_err(|_| failed())?;
        RelayStream::Tls(Box::new(tls))
    } else {
        return Err(failed());
    };
    let config = WebSocketConfig::default()
        .read_buffer_size(CHUNK)
        .write_buffer_size(0)
        .max_write_buffer_size(CHUNK + 4096)
        .max_frame_size(Some(CHUNK + RECEIPT))
        .max_message_size(Some(CHUNK + RECEIPT));
    let mut request = relay
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| failed())?;
    for (name, value) in auth_headers(token)? {
        request.headers_mut().insert(name, value);
    }
    request
        .headers_mut()
        .insert("plak-runner-role", HeaderValue::from_static(role.name()));
    if no_replace {
        request
            .headers_mut()
            .insert("plak-runner-no-replace", HeaderValue::from_static("1"));
    }
    if let Some(channel) = channel {
        request.headers_mut().insert(
            "plak-runner-channel",
            HeaderValue::from_str(channel).map_err(|_| failed())?,
        );
    }
    if let Some(cap) = cap {
        request
            .headers_mut()
            .insert("plak-runner-channels", HeaderValue::from(cap));
    }
    let (socket, response) =
        tokio_tungstenite::client_async_with_config(request, stream, Some(config))
            .await
            .map_err(upgrade_error)?;
    let wanted = response.headers().get("plak-runner-load").map(|value| {
        if value == "2" {
            Wanted::Readings
        } else {
            Wanted::Load
        }
    });
    Ok((socket, wanted))
}

enum RelayEvent {
    Consumed(String),
    Credit,
}

async fn bridge(
    socket: WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    wire: DuplexStream,
    mut probe: tokio::time::Interval,
    channels: Option<ChannelRequests>,
) -> io::Result<()> {
    let (mut sink, mut source) = socket.split();
    let (mut output, mut input) = tokio::io::split(wire);
    let (notify, mut events) = mpsc::channel(WINDOW * 2);
    let receive = async {
        loop {
            let event = match timeout(DEAD, source.next()).await.map_err(|_| failed())? {
                Some(Ok(Message::Binary(bytes))) if bytes.len() > RECEIPT => {
                    let (receipt, payload) = bytes.split_at(RECEIPT);
                    let receipt = std::str::from_utf8(receipt).map_err(|_| failed())?;
                    if uuid::Uuid::parse_str(receipt).is_err() {
                        return Err(failed());
                    }
                    timeout(IO_WAIT, input.write_all(payload))
                        .await
                        .map_err(|_| failed())??;
                    RelayEvent::Consumed(receipt.to_owned())
                }
                Some(Ok(Message::Text(text))) if text == CREDIT => RelayEvent::Credit,
                Some(Ok(Message::Text(text))) if text == IDLE => continue,
                Some(Ok(Message::Text(text)))
                    if channels.is_some() && channel_id(&text).is_some() =>
                {
                    if let (Some(channels), Some(id)) = (&channels, channel_id(&text)) {
                        let _ = channels.try_send(id);
                    }
                    continue;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return Err(failed()),
            };
            notify.try_send(event).map_err(|_| failed())?;
        }
    };
    let send = async {
        let mut outstanding = 0;
        let mut bytes = vec![0; CHUNK];
        loop {
            let message = tokio::select! {
                event = events.recv() => match event {
                    Some(RelayEvent::Consumed(receipt)) => Message::Text(format!("{READ}{receipt}").into()),
                    Some(RelayEvent::Credit) if outstanding > 0 => {
                        outstanding -= 1;
                        continue;
                    }
                    _ => return Err(failed()),
                },
                read = output.read(&mut bytes), if outstanding < WINDOW => {
                    let n = read?;
                    if n == 0 {
                        return Ok(());
                    }
                    outstanding += 1;
                    Message::Binary(bytes[..n].to_vec().into())
                }
                _ = probe.tick() => Message::Text(PROBE.into()),
            };
            timeout(IO_WAIT, sink.send(message))
                .await
                .map_err(|_| failed())?
                .map_err(|_| failed())?;
        }
    };
    tokio::select! {
        result = receive => result,
        result = send => result,
    }
}
