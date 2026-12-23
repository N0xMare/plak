//! Browser `/wire` WebSocket upgrade and bidirectional frame pump.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use http::header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, UPGRADE};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use plakd_core::home::IngressIdentity;
use plakd_core::home::socket::{Opened, Upgrade};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};

use crate::supervisor::{ActorBus, NativeSocketStreams};

use super::ServerState;
use super::http_util::{empty_response, single_header_optional};

const WIRE_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024 + 4_096;
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) async fn serve_wire_upgrade(
    state: &ServerState,
    identity: IngressIdentity,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let Ok(Some(ws_key)) = single_header_optional(req.headers(), SEC_WEBSOCKET_KEY.as_str()) else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let accept = derive_accept_key(ws_key.as_bytes());

    let ticket = match state.bus.home_open_wire(&identity).await {
        Ok(Opened::Upgrade(ticket)) => ticket,
        Ok(Opened::Refused) => return empty_response(StatusCode::FORBIDDEN),
        Ok(Opened::RetryLater) | Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    };

    let streams = match state.bus.home_upgrade_wire(ticket).await {
        Ok(Ok(streams)) => streams,
        Ok(Err(Upgrade::Forbidden)) => return empty_response(StatusCode::FORBIDDEN),
        Ok(Err(Upgrade::Unavailable | Upgrade::Accepted)) | Err(_) => {
            return empty_response(StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    if state.draining.load(Ordering::Acquire) {
        streams.socket.close_with(1012, "service restart");
        state.bus.home_wire_closed(streams.socket).await;
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    }

    let bus = state.bus.clone();
    let draining = Arc::clone(&state.draining);
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else {
            bus.home_wire_closed(streams.socket).await;
            return;
        };
        if draining.load(Ordering::Acquire) {
            streams.socket.close_with(1012, "service restart");
        }
        let ws = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(wire_ws_config()),
        )
        .await;
        run_wire_websocket(bus, streams, ws).await;
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

fn wire_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(WIRE_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(WIRE_MAX_MESSAGE_BYTES))
}

async fn run_wire_websocket<S>(
    bus: ActorBus,
    mut streams: NativeSocketStreams,
    ws: WebSocketStream<S>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let socket = streams.socket;
    let (mut ws_sink, mut ws_stream) = ws.split();
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Message>(16);

    let writer_socket = socket.clone();
    let writer = async move {
        loop {
            tokio::select! {
                biased;
                closed = &mut streams.close_rx => {
                    // Deliver any frames already queued before sending Close
                    // (e.g. a `hello` refusal frame followed by close 1008).
                    while let Ok(frame) = streams.frames_rx.try_recv() {
                        let len = frame.len();
                        let send_res = tokio::time::timeout(
                            WS_CLOSE_TIMEOUT,
                            ws_sink.send(Message::Text(frame.into())),
                        )
                        .await;
                        writer_socket.release_buffered(len);
                        if !matches!(send_res, Ok(Ok(()))) {
                            break;
                        }
                    }
                    if let Ok((code, reason)) = closed {
                        let frame = CloseFrame {
                            code: CloseCode::from(code),
                            reason: reason.into(),
                        };
                        let _ = tokio::time::timeout(
                            WS_CLOSE_TIMEOUT,
                            ws_sink.send(Message::Close(Some(frame))),
                        )
                        .await;
                        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_sink.flush()).await;
                    }
                    break;
                }
                ctrl = ctrl_rx.recv() => {
                    if let Some(msg) = ctrl
                        && !matches!(
                            tokio::time::timeout(WS_WRITE_TIMEOUT, ws_sink.send(msg)).await,
                            Ok(Ok(()))
                        )
                    {
                        break;
                    }
                }
                frame = streams.frames_rx.recv() => {
                    let Some(frame) = frame else { break };
                    let len = frame.len();
                    let sent = tokio::time::timeout(
                        WS_WRITE_TIMEOUT,
                        ws_sink.send(Message::Text(frame.into())),
                    )
                    .await;
                    writer_socket.release_buffered(len);
                    if !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
            }
        }
    };

    let reader_bus = bus.clone();
    let reader_socket = socket.clone();
    let reader = async move {
        while let Some(item) = ws_stream.next().await {
            match item {
                Ok(Message::Text(text)) => {
                    if text.as_str() == "ping" {
                        let _ = ctrl_tx.try_send(Message::Text("pong".into()));
                        continue;
                    }
                    reader_bus
                        .home_wire_message(reader_socket.clone(), Some(text.to_string()))
                        .await;
                }
                Ok(Message::Binary(_)) => {
                    reader_bus
                        .home_wire_message(reader_socket.clone(), None)
                        .await;
                }
                Ok(Message::Ping(payload)) => {
                    let _ = ctrl_tx.try_send(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(_) | Message::Frame(_)) | Err(_) => break,
            }
        }
    };

    tokio::select! {
        () = writer => {}
        () = reader => {}
    }
    bus.home_wire_closed(socket).await;
}
