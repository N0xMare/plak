#[path = "peer.rs"]
mod peer;

use super::TestResult;
use plakous_providers::transport::{Client, Limits, Origin, TlsConfigIdentity};
use std::io;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

pub(super) async fn endpoint(
    identity: &[u8],
    response: Vec<u8>,
    stall: bool,
) -> TestResult<(Client, Origin, tokio::task::JoinHandle<io::Result<Vec<u8>>>)> {
    let (config, acceptor, certificate) = peer::tls(&[b"http/1.1"])?;
    let client = Client::with_tls_config_and_identity(
        Limits::default(),
        config,
        TlsConfigIdentity::from_parts(1, &[identity, certificate.as_ref()])?,
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = Origin::parse(&format!("https://{}/", listener.local_addr()?))?;
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut stream = acceptor.accept(stream).await?;
        let request = peer::read_request(&mut stream).await?;
        stream.write_all(&response).await?;
        if stall {
            let _ = stream.read(&mut [0]).await;
        } else {
            stream.shutdown().await?;
        }
        Ok(request)
    });
    Ok((client, origin, task))
}
