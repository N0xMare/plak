use std::io;
use std::sync::Arc;

use rustls::pki_types::ServerName;
use rustls::sign::CertifiedKey;
use rustls::time_provider::DefaultTimeProvider;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{TlsConnector, TlsStream};

use super::policy::{SERVER_NAME, alpn, client_config};
use super::{Relay, Role, failed};

pub(super) async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    wire: S,
    relay: &Relay,
    role: Role,
    key: Arc<CertifiedKey>,
    peer: Vec<u8>,
) -> io::Result<TlsStream<S>> {
    let url = relay.url.as_str();
    let clock = Arc::new(DefaultTimeProvider);
    let stream: TlsStream<S> = match role {
        Role::Runner => {
            let config = client_config(key, peer, url, clock).map_err(|_| failed())?;
            let server = ServerName::try_from(SERVER_NAME).map_err(|_| failed())?;
            TlsConnector::from(Arc::new(config))
                .connect(server, wire)
                .await
                .map_err(|_| failed())?
                .into()
        }
        #[cfg(test)]
        Role::Host => {
            let config =
                super::policy::server_config(key, peer, url, clock).map_err(|_| failed())?;
            tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(wire)
                .await
                .map_err(|_| failed())?
                .into()
        }
    };
    if stream.get_ref().1.alpn_protocol() != Some(alpn(url).as_slice()) {
        return Err(failed());
    }
    Ok(stream)
}
