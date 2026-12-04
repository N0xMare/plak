//! Shared synthetic TLS upstream for gateway tests.

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A loopback TLS upstream recording each whole request.
pub(crate) struct Upstream {
    pub(crate) client: plakous_providers::transport::Client,
    pub(crate) origin: plakous_providers::transport::Origin,
    pub(crate) requests: Arc<Mutex<Vec<Vec<u8>>>>,
}

/// How a fixture upstream answers one whole request: status line,
/// content type and body.
pub(crate) type Respond = Arc<dyn Fn(&[u8]) -> (&'static str, &'static str, Vec<u8>) + Send + Sync>;

/// A loopback TLS upstream answering each whole request with `respond`.
pub(crate) async fn upstream_with(respond: Respond) -> TestResult<Upstream> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let certificate = cert.der().clone();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        signing_key.serialize_der(),
    ));
    let server = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key)?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate.clone())?;
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let identity =
        plakous_providers::transport::TlsConfigIdentity::from_parts(1, &[certificate.as_ref()])?;
    let client = plakous_providers::transport::Client::with_tls_config_and_identity(
        plakous_providers::transport::Limits::default(),
        tls,
        identity,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = plakous_providers::transport::Origin::parse(&format!(
        "https://{}/",
        listener.local_addr()?
    ))?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let recorded = Arc::clone(&recorded);
            let respond = Arc::clone(&respond);
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buffer = [0_u8; 8192];
                loop {
                    if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let (status, content_type, body) = respond(&request);
                recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request);
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Ok(Upstream {
        client,
        origin,
        requests,
    })
}

impl Upstream {
    pub(crate) fn take(&self) -> Vec<Vec<u8>> {
        std::mem::take(
            &mut *self
                .requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}
