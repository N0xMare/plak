//! TCP or TLS streams to a host, the authenticated WebSocket upgrade and
//! single HTTP/1.1 requests.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::header::HeaderValue;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::{Error, Host, Result};

const DIAL: Duration = Duration::from_secs(15);
/// One frame is at most 16 MiB of JSON; allow the WebSocket some room.
const MAX_MESSAGE: usize = 32 * 1024 * 1024;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub(crate) type Stream = Box<dyn Io>;

/// A connection failure to `host`, keeping its cause.
fn failed(host: &Host, source: impl Into<crate::Source>) -> Error {
    Error::Connect {
        url: host.origin(),
        source: source.into(),
    }
}

fn timed_out(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{what} timed out"))
}

async fn dial(host: &Host) -> Result<Stream> {
    let failed = |source: crate::Source| failed(host, source);
    let name = host.url.host_str().unwrap_or_default().to_owned();
    let port = host.url.port_or_known_default().unwrap_or(443);
    let connect = async {
        let tcp = TcpStream::connect((name.trim_matches(['[', ']']), port))
            .await
            .map_err(|error| failed(error.into()))?;
        tcp.set_nodelay(true)
            .map_err(|error| failed(error.into()))?;
        if host.url.scheme() == "http" {
            return Ok(Box::new(tcp) as Stream);
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| failed(error.into()))?
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth();
        let server = ServerName::try_from(name.clone()).map_err(|error| failed(error.into()))?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(server, tcp)
            .await
            .map_err(|error| failed(error.into()))?;
        Ok(Box::new(tls) as Stream)
    };
    tokio::time::timeout(DIAL, connect)
        .await
        .map_err(|_| failed(timed_out("the connection").into()))?
}

fn header(value: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(value)
        .map_err(|_| Error::Config("a credential is not a valid header value".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

/// Opens `/wire` with `Origin` and the host's credentials.
pub(crate) async fn websocket(host: &Host) -> Result<WebSocketStream<Stream>> {
    let stream = dial(host).await?;
    let scheme = if host.url.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    let mut url = host.url.clone();
    let _ = url.set_scheme(scheme);
    url.set_path("/wire");
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| Error::Config(error.to_string()))?;
    let headers = request.headers_mut();
    headers.insert("origin", header(&host.origin())?);
    for (name, value) in host.credentials()? {
        headers.insert(name, header(&value)?);
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let upgrade = tokio_tungstenite::client_async_with_config(request, stream, Some(config));
    match tokio::time::timeout(DIAL, upgrade).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
            let status = response.status().as_u16();
            if matches!(status, 401 | 403) {
                Err(Error::Auth { status })
            } else {
                Err(failed(host, format!("the upgrade answered HTTP {status}")))
            }
        }
        Ok(Err(error)) => Err(failed(host, error)),
        Err(_) => Err(failed(host, timed_out("the upgrade"))),
    }
}

/// One request's answer: its status, `ETag` and body.
pub(crate) struct Reply {
    pub status: u16,
    pub etag: Option<String>,
    pub body: Vec<u8>,
}

/// Sends one request to `path` with `Origin` and the host's credentials.
pub(crate) async fn http(
    host: &Host,
    method: &str,
    path: &str,
    extra: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> Result<Reply> {
    let mut headers = vec![("origin", host.origin())];
    headers.extend(host.credentials()?);
    send(host, method, path, headers, extra, body).await
}

/// Sends one request to an `/admin` `path` with the owner's credentials and
/// no `Origin`, which the admin surface refuses.
pub(crate) async fn admin(
    host: &Host,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Reply> {
    admin_with_headers(host, method, path, &[], body).await
}

pub(crate) async fn admin_with_headers(
    host: &Host,
    method: &str,
    path: &str,
    extra: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> Result<Reply> {
    send(host, method, path, host.admin_credentials()?, extra, body).await
}

async fn send(
    host: &Host,
    method: &str,
    path: &str,
    credentials: Vec<(&'static str, String)>,
    extra: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> Result<Reply> {
    let failed = |source: crate::Source| failed(host, source);
    let stream = dial(host).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .map_err(|error| failed(error.into()))?;
    tokio::spawn(connection);
    let authority = host.url[url::Position::BeforeHost..url::Position::AfterPort].to_owned();
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", authority);
    for (name, value) in credentials {
        request = request.header(name, header(&value)?);
    }
    for (name, value) in extra {
        request = request.header(*name, value);
    }
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let request = request
        .body(Full::new(Bytes::from(body.unwrap_or_default())))
        .map_err(|error| Error::Config(error.to_string()))?;
    let exchange = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| Error::Closed(error.to_string()))?;
        let status = response.status().as_u16();
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|error| Error::Closed(error.to_string()))?
            .to_bytes()
            .to_vec();
        Ok(Reply { status, etag, body })
    };
    let reply = tokio::time::timeout(Duration::from_secs(60), exchange)
        .await
        .map_err(|_| Error::Timeout("the HTTP response"))??;
    if matches!(reply.status, 401 | 403) {
        return Err(Error::Auth {
            status: reply.status,
        });
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn gateway_refresh_distinguishes_status_from_lost_answer_and_dial_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = Host::new(
            "test".into(),
            serde_json::from_value(serde_json::json!({
                "url": format!("http://{}", listener.local_addr().unwrap())
            }))
            .unwrap(),
        )
        .unwrap();
        let body = serde_json::json!({});
        let write = || crate::routes::post(&host, "/api/gateway/status", &body);
        for response in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{",
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 26\r\n\r\n{\"gateway\":\"unconfigured\"}",
        ] {
            let serve = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n{}") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(response.as_bytes()).await.unwrap();
            };
            let ((), result) = tokio::join!(serve, write());
            if response.starts_with("HTTP/1.1 503") {
                assert_eq!(result.unwrap()["gateway"], "unconfigured");
            } else {
                assert!(matches!(result, Err(Error::Closed(_))));
            }
        }
        drop(listener);
        assert!(matches!(write().await, Err(Error::Connect { .. })));
    }
}
