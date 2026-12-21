//! An MCP server's bearer in the gateway's custody: `gateway.toml` names
//! the server's one URL under `[mcp.<id>]`, the `mcp-<id>` account is listed
//! and holds the key `key set` stores, and a relay reaches exactly that URL
//! by POST with the bearer injected, audited, and refused once the account
//! is disabled.

use plakous::gateway::protocol::GatewayAccount;
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse, DisableTarget};
use plakous::gateway::{
    GatewayCustody, GatewayEndpoint, GatewayHttpTransport, mcp_account, mcp_pin_binding,
};
use plakous::runtime::{HttpRequest, HttpTransport as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::home;
use crate::tests::fixture::GatewayFixture;
use crate::{GatewayAddress, client};

const SERVER: &str = "lebop_docs";
const TOKEN: &str = "synthetic-mcp-bearer";

fn headers(kind: &str) -> Option<&'static [&'static str]> {
    kind.starts_with("mcp-").then_some(&["authorization"])
}

fn custody(address: &GatewayAddress) -> GatewayCustody {
    let GatewayAddress::Unix(socket) = address else {
        panic!("the fixture serves a Unix socket");
    };
    GatewayCustody::connect(GatewayEndpoint::Unix(socket.clone()), None, headers).unwrap()
}

/// Answers one request with a JSON-RPC result; returns its head.
async fn serve_one(listener: &TcpListener) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0_u8; 1];
        socket.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|value| value.trim().to_owned())
        })
        .map_or(0, |value| value.parse().unwrap());
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    let reply = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    head
}

/// Posts one ping over `transport` to `url`; the status and body, or why
/// the relay refused.
async fn post(transport: &GatewayHttpTransport, url: &str) -> Result<(u16, String), String> {
    let request = HttpRequest::new("POST", url)
        .header("content-type", "application/json")
        .body(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_vec());
    let response = transport
        .send(request)
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await {
        bytes.extend(chunk.map_err(|error| error.to_string())?);
    }
    Ok((status, String::from_utf8(bytes).unwrap()))
}

fn admin(address: &GatewayAddress, request: &AdminRequest) -> AdminResponse {
    client::admin(address, request).unwrap()
}

#[test]
fn a_custodied_mcp_bearer_reaches_only_its_pinned_url_audited_and_kill_switchable() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{origin}/mcp");
    let (dir, paths) = home();
    let gateway = GatewayFixture::start_configured(
        &paths,
        &dir.path().join("state"),
        &format!("[mcp.{SERVER}]\nurl = \"{url}\"\n"),
    );
    let address = gateway.address();
    let account = mcp_account(SERVER);
    assert_eq!(account, "mcp-lebop-docs");
    let AdminResponse::Accounts { accounts } = admin(&address, &AdminRequest::List {}) else {
        panic!("not an accounts reply");
    };
    assert!(accounts.iter().any(|listed| listed.as_str() == account));

    let custody = custody(&address);
    let transport = GatewayHttpTransport::new(&custody, &account, &origin, 1 << 20, 1 << 20)
        .unwrap()
        .pinned_to(&mcp_pin_binding(&url));

    // No key yet: nothing is relayed, and the remedy names the account.
    let unset = runtime.block_on(post(&transport, &url)).unwrap_err();
    assert!(
        unset.contains(&format!("plak-gateway key set {account}")),
        "{unset}"
    );

    let stored = admin(
        &address,
        &AdminRequest::KeySet {
            account: GatewayAccount::new(account.clone()).unwrap(),
            secret: plakous::gateway::protocol::SecretText::new(zeroize::Zeroizing::new(
                TOKEN.to_owned(),
            ))
            .unwrap(),
        },
    );
    assert!(
        matches!(stored, AdminResponse::Changed { .. }),
        "{stored:?}"
    );

    // The pinned URL gets the bearer; the placeholder never leaves.
    let (head, answer) =
        runtime.block_on(async { tokio::join!(serve_one(&listener), post(&transport, &url)) });
    assert_eq!(
        answer.unwrap(),
        (200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_owned())
    );
    assert!(head.starts_with("POST /mcp HTTP/1.1\r\n"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("authorization: bearer {TOKEN}\r\n")),
        "the bearer was not injected"
    );
    assert!(!head.contains("plak-custodied"));

    // Another path on the same origin is not pinned: the gateway refuses it.
    let other = runtime
        .block_on(post(&transport, &format!("{origin}/admin")))
        .unwrap_err();
    assert!(other.contains("credential gateway relay failed"), "{other}");
    // A transport that expects another URL's pin refuses before relaying.
    let elsewhere = GatewayHttpTransport::new(&custody, &account, &origin, 1 << 20, 1 << 20)
        .unwrap()
        .pinned_to(&mcp_pin_binding(&format!("{origin}/other")));
    let refused = runtime.block_on(post(&elsewhere, &url)).unwrap_err();
    assert!(refused.contains("does not pin this URL"), "{refused}");

    // The kill switch refuses the account's next relay.
    admin(
        &address,
        &AdminRequest::Disable {
            target: DisableTarget::Account {
                account: GatewayAccount::new(account.clone()).unwrap(),
            },
            cut: false,
        },
    );
    let disabled = runtime.block_on(post(&transport, &url)).unwrap_err();
    assert!(disabled.contains("disabled"), "{disabled}");

    // Drain the fixture so the background audit writer flushes before reading.
    drop(gateway);

    // The relay is audited with its account and upstream, never the key.
    let lines =
        crate::audit::read_lines(&crate::server_config::audit_dir(&paths), None, None).unwrap();
    let joined = lines.join("\n");
    assert!(!joined.contains(TOKEN));
    assert!(
        lines.iter().any(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            entry["account"] == account.as_str()
                && entry["upstream_path"] == "/mcp"
                && entry["upstream_status"] == 200
        }),
        "no relay record: {joined}"
    );
}
