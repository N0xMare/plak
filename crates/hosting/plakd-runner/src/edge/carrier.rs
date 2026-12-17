use std::io;
use std::sync::Arc;

use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::pki_types::ServerName;
use rustls::sign::CertifiedKey;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{TlsConnector, TlsStream};

use super::policy::{Pin, SERVER_NAME, alpn};
use super::{Relay, Role, failed};

pub(super) async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    wire: S,
    relay: &Relay,
    role: Role,
    key: Arc<CertifiedKey>,
    peer: Vec<u8>,
) -> io::Result<TlsStream<S>> {
    if key.cert.first().is_none_or(|ours| ours.as_ref() == peer) {
        return Err(failed());
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pin = Arc::new(Pin::new(peer, provider.clone()));
    let alpn = alpn(relay.url.as_str());
    let stream: TlsStream<S> = match role {
        Role::Runner => {
            let mut config = rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|_| failed())?
                .dangerous()
                .with_custom_certificate_verifier(pin)
                .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(key)));
            config.alpn_protocols = vec![alpn.clone()];
            config.resumption = Resumption::disabled();
            config.enable_sni = false;
            let server = ServerName::try_from(SERVER_NAME).map_err(|_| failed())?;
            TlsConnector::from(Arc::new(config))
                .connect(server, wire)
                .await
                .map_err(|_| failed())?
                .into()
        }
        #[cfg(test)]
        Role::Host => {
            let mut config = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|_| failed())?
                .with_client_cert_verifier(pin)
                .with_cert_resolver(Arc::new(
                    rustls::server::AlwaysResolvesServerRawPublicKeys::new(key),
                ));
            config.alpn_protocols = vec![alpn.clone()];
            config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
            config.send_tls13_tickets = 0;
            tokio_rustls::TlsAcceptor::from(Arc::new(config))
                .accept(wire)
                .await
                .map_err(|_| failed())?
                .into()
        }
    };
    if stream.get_ref().1.alpn_protocol() != Some(alpn.as_slice()) {
        return Err(failed());
    }
    Ok(stream)
}
