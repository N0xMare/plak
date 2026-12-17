//! A scripted loopback HTTP/1.1 peer that records every request it reads.
//!
//! Each accepted connection carries one request and one reply, then closes.
//! The reply is chosen by the responder from the raw request bytes, so one
//! peer can answer catalog reads, discovery and inference in any order.

use std::io;
use std::sync::{Arc, Mutex};

use plakous_providers::transport::{Client, Limits, Origin, TlsConfigIdentity};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use super::TestResult;

/// Chooses the raw HTTP response for one raw request.
pub type Responder = Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;

/// A running peer. Dropping it stops accepting.
pub struct Peer {
    /// A client that trusts only this peer's certificate (TLS peers).
    pub client: Client,
    /// `https://127.0.0.1:PORT/`.
    pub origin: Origin,
    /// The bound authority, `127.0.0.1:PORT`.
    pub authority: String,
    captured: Arc<Mutex<Vec<Vec<u8>>>>,
    task: JoinHandle<()>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Peer {
    /// Every request read so far, in arrival order.
    pub fn take(&self) -> Vec<Vec<u8>> {
        std::mem::take(
            &mut *self
                .captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// A client that sends requests for each of `origins` to this peer
    /// instead (the repository-only dial override), so a route bound to a
    /// production origin keeps that origin's identity.
    pub fn dialing(&self, origins: &[&str]) -> TestResult<Client> {
        let mut client = self.client.clone();
        for origin in origins {
            client = Client::new_http1(Limits::for_streaming_inference())?.with_test_dial_override(
                Origin::parse(origin)?,
                self.origin.clone(),
                client,
            );
        }
        Ok(client)
    }

    /// A TLS peer with a fresh self-signed loopback certificate.
    pub async fn tls(responder: Responder) -> TestResult<Self> {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".to_owned(), "localhost".to_owned()])?;
        let certificate = cert.der().clone();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
        let mut server = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)?;
        server.alpn_protocols = vec![b"http/1.1".to_vec()];
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(certificate.to_vec()))?;
        let client = Client::with_tls_config_and_identity(
            Limits::for_streaming_inference(),
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth(),
            TlsConfigIdentity::from_parts(1, &[b"plakous-parity-peer-v1", certificate.as_ref()])?,
        )?;
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let authority = listener.local_addr()?.to_string();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let acceptor = acceptor.clone();
                    let captured = Arc::clone(&captured);
                    let responder = Arc::clone(&responder);
                    tokio::spawn(async move {
                        if let Ok(stream) = acceptor.accept(stream).await {
                            let _ = serve(stream, &responder, &captured).await;
                        }
                    });
                }
            })
        };
        Ok(Self {
            client,
            origin: Origin::parse(&format!("https://{authority}/"))?,
            authority,
            captured,
            task,
        })
    }

    /// A plain HTTP peer, for the operator-configured compatible endpoint.
    pub async fn plain(responder: Responder) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let authority = listener.local_addr()?.to_string();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let task = {
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let captured = Arc::clone(&captured);
                    let responder = Arc::clone(&responder);
                    tokio::spawn(async move {
                        let _ = serve(stream, &responder, &captured).await;
                    });
                }
            })
        };
        Ok(Self {
            client: Client::new_http1(Limits::for_streaming_inference())?,
            // The transport origin is HTTPS-only; a plain peer is reached
            // through the operator endpoint URL instead.
            origin: Origin::parse(&format!("https://{authority}/"))?,
            authority,
            captured,
            task,
        })
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    responder: &Responder,
    captured: &Mutex<Vec<Vec<u8>>>,
) -> io::Result<()> {
    let request = read_request(&mut stream).await?;
    let reply = responder(&request);
    if let Ok(mut captured) = captured.lock() {
        captured.push(request);
    }
    stream.write_all(&reply).await?;
    stream.shutdown().await
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4_096];
    let head_end = loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "request head"));
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&request[..head_end]);
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while request.len() < head_end + length {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "request body"));
        }
        request.extend_from_slice(&buffer[..read]);
    }
    Ok(request)
}

/// A complete `200` reply with `content-type` and `body`.
pub fn ok(content_type: &str, extra_headers: &str, body: &[u8]) -> Vec<u8> {
    reply("200 OK", content_type, extra_headers, body)
}

/// A complete reply with an explicit status line.
pub fn reply(status: &str, content_type: &str, extra_headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

/// The request line of a raw request.
pub fn request_line(request: &[u8]) -> &str {
    let end = request
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(request.len());
    std::str::from_utf8(&request[..end]).unwrap_or("")
}
