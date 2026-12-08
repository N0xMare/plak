use std::io::Write as _;
use std::sync::Arc;

use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::pki_types::ServerName;
use rustls::sign::CertifiedKey;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{
    Carrier, Pin, SERVER_NAME, alpn, base64url_encode, printed_public_key, private_key, public_key,
};

const ROUTE: &str = "wss://relay.example/v1/test/aaaa/home";
/// A route the native runner accepts.
const RELAY: &str = "wss://edge.invalid/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-000000000001";

fn key() -> Arc<CertifiedKey> {
    let document =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    private_key(&base64url_encode(document.as_ref())).unwrap()
}

fn spki(key: &CertifiedKey) -> Vec<u8> {
    public_key(&printed_public_key(key)).unwrap()
}

/// A buffered runner end with the native carrier's configuration, for
/// record-level faults the async carrier cannot inject.
fn native_runner(key: Arc<CertifiedKey>, host: Vec<u8>, route: &str) -> rustls::ClientConnection {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pin = Arc::new(Pin::new(host, provider.clone()));
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(pin)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(key)));
    config.alpn_protocols = vec![alpn(route)];
    config.resumption = Resumption::disabled();
    config.enable_sni = false;
    rustls::ClientConnection::new(Arc::new(config), ServerName::try_from(SERVER_NAME).unwrap())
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

/// Moves ciphertext between the hosted host end and a transport until `want`
/// plaintext arrived or the transport closed or stalled.
async fn drive(
    host: &mut Carrier,
    wire: &mut tokio::io::DuplexStream,
    want: usize,
) -> Result<Vec<u8>, String> {
    let mut plaintext = Vec::new();
    let mut buffer = vec![0; 64 * 1024];
    while plaintext.len() < want {
        let outgoing = host.take_outgoing();
        if !outgoing.is_empty() {
            wire.write_all(&outgoing).await.map_err(|e| e.to_string())?;
        }
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), wire.read(&mut buffer))
            .await
            .map_err(|_| "stalled".to_owned())?
            .map_err(|e| e.to_string())?;
        if read == 0 {
            return Err("closed".into());
        }
        host.receive(&buffer[..read]).map_err(|e| e.to_string())?;
        plaintext.extend(host.take_plaintext());
    }
    Ok(plaintext)
}

#[tokio::test]
async fn hosted_host_interoperates_with_the_native_runner_carrier() {
    let (host_key, runner_key) = (key(), key());
    let mut host = Carrier::host(host_key.clone(), spki(&runner_key), RELAY).unwrap();
    let (near, mut far) = tokio::io::duplex(64 * 1024);
    let host_pin = spki(&host_key);
    let runner = tokio::spawn(async move {
        let mut stream =
            plakd_runner::edge::runner_carrier(near, RELAY, runner_key, host_pin).await?;
        let mut intent = [0_u8; 1];
        stream.read_exact(&mut intent).await?;
        stream.write_all(&vec![7_u8; 100 * 1024]).await?;
        stream.flush().await?;
        Ok::<_, std::io::Error>((intent, stream))
    });
    // The intent byte is queued before the handshake completes.
    host.send(&[1]).unwrap();
    let received = drive(&mut host, &mut far, 100 * 1024).await.unwrap();
    assert!(host.established());
    assert_eq!(received, vec![7_u8; 100 * 1024]);
    let (intent, _stream) = runner.await.unwrap().unwrap();
    assert_eq!(intent, [1]);
}

#[tokio::test]
async fn the_native_runner_carrier_refuses_another_host_key() {
    let (host_key, runner_key, other) = (key(), key(), key());
    let mut host = Carrier::host(host_key, spki(&runner_key), RELAY).unwrap();
    let (near, mut far) = tokio::io::duplex(64 * 1024);
    let runner = tokio::spawn(plakd_runner::edge::runner_carrier(
        near,
        RELAY,
        runner_key,
        spki(&other),
    ));
    host.send(&[1]).unwrap();
    assert!(drive(&mut host, &mut far, 1).await.is_err());
    assert!(!host.established());
    assert!(runner.await.unwrap().is_err());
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
