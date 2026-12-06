use std::io::{Read as _, Write as _};
use std::sync::Arc;

use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::pki_types::ServerName;
use rustls::sign::CertifiedKey;

use super::{Carrier, Pin, alpn, base64url_encode, printed_public_key, private_key, public_key};

const ROUTE: &str = "wss://relay.example/v1/test/aaaa/home";

fn key() -> Arc<CertifiedKey> {
    let document =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    private_key(&base64url_encode(document.as_ref())).unwrap()
}

fn spki(key: &CertifiedKey) -> Vec<u8> {
    public_key(&printed_public_key(key)).unwrap()
}

/// The native runner end exactly as `plakd runner connect --edge` builds it,
/// on rustls's buffered connection.
fn native_runner(key: Arc<CertifiedKey>, host: Vec<u8>, route: &str) -> rustls::ClientConnection {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pin = Arc::new(Pin {
        peer: host,
        provider: provider.clone(),
    });
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(pin)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(key)));
    config.alpn_protocols = vec![alpn(route)];
    config.resumption = Resumption::disabled();
    config.enable_sni = false;
    rustls::ClientConnection::new(
        Arc::new(config),
        ServerName::try_from("runner-edge.invalid").unwrap(),
    )
    .unwrap()
}

/// Runs both ends until neither has bytes to move.
fn shuttle(host: &mut Carrier, runner: &mut rustls::ClientConnection) -> Result<(), String> {
    for _ in 0..16 {
        let mut toward_host = Vec::new();
        while runner.wants_write() {
            runner
                .write_tls(&mut toward_host)
                .map_err(|e| e.to_string())?;
        }
        if !toward_host.is_empty() {
            host.receive(&toward_host).map_err(|e| e.to_string())?;
        }
        let toward_runner = host.take_outgoing();
        if !toward_runner.is_empty() {
            runner
                .read_tls(&mut toward_runner.as_slice())
                .map_err(|e| e.to_string())?;
            runner.process_new_packets().map_err(|e| e.to_string())?;
        }
        if toward_host.is_empty() && toward_runner.is_empty() {
            return Ok(());
        }
    }
    Ok(())
}

#[test]
fn hosted_host_authenticates_the_native_runner_end() {
    let (host_key, runner_key) = (key(), key());
    let mut host = Carrier::host(host_key.clone(), spki(&runner_key), ROUTE).unwrap();
    let mut runner = native_runner(runner_key, spki(&host_key), ROUTE);
    // The intent byte is queued before the handshake completes.
    host.send(&[1]).unwrap();
    shuttle(&mut host, &mut runner).unwrap();
    assert!(host.established());
    let mut intent = [0_u8; 1];
    runner.reader().read_exact(&mut intent).unwrap();
    assert_eq!(intent, [1]);
    runner.writer().write_all(b"hello frame").unwrap();
    shuttle(&mut host, &mut runner).unwrap();
    assert_eq!(host.take_plaintext(), b"hello frame");
}

#[test]
fn both_hosted_ends_interoperate() {
    let (host_key, runner_key) = (key(), key());
    let mut host = Carrier::host(host_key.clone(), spki(&runner_key), ROUTE).unwrap();
    let mut runner = Carrier::runner(runner_key, spki(&host_key), ROUTE).unwrap();
    host.send(&[1]).unwrap();
    for _ in 0..8 {
        let up = runner.take_outgoing();
        host.receive(&up).unwrap();
        let down = host.take_outgoing();
        runner.receive(&down).unwrap();
    }
    assert!(host.established() && runner.established());
    assert_eq!(runner.take_plaintext(), [1]);
    let big = vec![7_u8; 100 * 1024];
    runner.send(&big).unwrap();
    host.receive(&runner.take_outgoing()).unwrap();
    assert_eq!(host.take_plaintext(), big);
}

#[test]
fn wrong_pin_or_route_never_establishes() {
    let (host_key, runner_key, other) = (key(), key(), key());
    // The host pinned another runner key.
    let mut host = Carrier::host(host_key.clone(), spki(&other), ROUTE).unwrap();
    let mut runner = native_runner(runner_key.clone(), spki(&host_key), ROUTE);
    assert!(shuttle(&mut host, &mut runner).is_err());
    assert!(!host.established());
    // The runner pinned another host key.
    let mut host = Carrier::host(host_key.clone(), spki(&runner_key), ROUTE).unwrap();
    let mut runner = native_runner(runner_key.clone(), spki(&other), ROUTE);
    assert!(shuttle(&mut host, &mut runner).is_err());
    assert!(!host.established());
    // Another relay route binds another ALPN.
    let mut host = Carrier::host(host_key.clone(), spki(&runner_key), ROUTE).unwrap();
    let mut runner = native_runner(runner_key, spki(&host_key), "wss://relay.example/v1/x/b/h");
    assert!(shuttle(&mut host, &mut runner).is_err());
    assert!(!host.established());
    // Equal keys are refused before any handshake.
    assert!(Carrier::host(host_key.clone(), spki(&host_key), ROUTE).is_err());
}

fn established() -> (Carrier, rustls::ClientConnection) {
    let (host_key, runner_key) = (key(), key());
    let mut host = Carrier::host(host_key.clone(), spki(&runner_key), ROUTE).unwrap();
    let mut runner = native_runner(runner_key, spki(&host_key), ROUTE);
    shuttle(&mut host, &mut runner).unwrap();
    assert!(host.established());
    (host, runner)
}

fn record(runner: &mut rustls::ClientConnection, text: &[u8]) -> Vec<u8> {
    runner.writer().write_all(text).unwrap();
    let mut bytes = Vec::new();
    runner.write_tls(&mut bytes).unwrap();
    bytes
}

#[test]
fn tampered_or_reordered_records_fail_the_carrier() {
    let (mut host, mut runner) = established();
    let mut tampered = record(&mut runner, b"first");
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert!(host.receive(&tampered).is_err());

    let (mut host, mut runner) = established();
    let first = record(&mut runner, b"first");
    let second = record(&mut runner, b"second");
    assert!(host.receive(&second).is_err());
    let _ = first;

    let (mut host, mut runner) = established();
    let first = record(&mut runner, b"first");
    host.receive(&first).unwrap();
    assert_eq!(host.take_plaintext(), b"first");
    // A replayed record is out of sequence.
    assert!(host.receive(&first).is_err());
}
