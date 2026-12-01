use plakous_providers::transport::{Phase, TransmissionFact};
use std::sync::atomic::AtomicBool;

use crate::mcp::surface::protocol::{Error as WireError, Params, Request as RpcRequest};
use crate::mcp::surface::wire_budget::Budget;

use super::*;
use crate::mcp::surface::spec::McpServerSpec;

type TestResult = Result<(), Box<dyn Error>>;

fn refused(url: &str) -> bool {
    McpHttpEndpoint::new(url).is_err_and(|error| error.kind() == McpErrorKind::Definition)
}

#[test]
fn urls_are_https_or_plain_http_to_a_loopback_literal() -> TestResult {
    let remote = McpHttpEndpoint::new("https://mcp.example.com/v1/mcp?tenant=a")?;
    assert_eq!(remote.path_and_query, "/v1/mcp?tenant=a");
    assert!(!remote.origin.is_loopback_http());
    let local = McpHttpEndpoint::new("http://127.0.0.1:8931/mcp")?;
    assert!(local.origin.is_loopback_http());
    assert_eq!(local.origin.binding_authority(), "127.0.0.1:8931");
    assert!(
        McpHttpEndpoint::new("http://[::1]:8931")?
            .origin
            .is_loopback_http()
    );
    assert_eq!(
        McpHttpEndpoint::new("https://mcp.example.com")?.path_and_query,
        "/"
    );
    for url in [
        "http://localhost:8931/mcp",
        "http://10.0.0.1/mcp",
        "http://mcp.example.com/mcp",
        "ftp://mcp.example.com/",
        "https://user:pass@mcp.example.com/mcp",
        "https://mcp.example.com/mcp#frag",
        "/mcp",
        "http://127.0.0.1:0/mcp",
    ] {
        assert!(refused(url), "{url}");
    }
    Ok(())
}

fn resolver(values: Vec<(McpHttpSecret, &'static str)>) -> McpHttpSecretResolver {
    Arc::new(move || {
        Ok(values
            .iter()
            .map(|(slot, value)| (slot.clone(), SensitiveBytes::new(value.as_bytes().to_vec())))
            .collect())
    })
}

#[test]
fn header_declarations_keep_authorization_and_transport_headers_out() -> TestResult {
    let endpoint = || McpHttpEndpoint::new("https://mcp.example.com/mcp");
    let api_key = HeaderName::from_static("x-api-key");
    let literal =
        |name: &'static str| (HeaderName::from_static(name), HeaderValue::from_static("v"));
    assert!(
        endpoint()?
            .with_headers([literal("authorization")])
            .is_err()
    );
    assert!(
        endpoint()?
            .with_headers([literal("mcp-session-id")])
            .is_err()
    );
    assert!(endpoint()?.with_headers([literal("accept")]).is_err());
    assert!(
        endpoint()?
            .with_headers([literal("x-tenant")])?
            .with_secret_headers(
                [McpHttpSecret::Header(HeaderName::from_static("x-tenant"))],
                resolver(Vec::new()),
            )
            .is_err(),
        "a header is literal or secret, not both"
    );
    assert!(
        endpoint()?
            .with_secret_headers(
                [McpHttpSecret::Bearer, McpHttpSecret::Header(AUTHORIZATION)],
                resolver(Vec::new()),
            )
            .is_err()
    );
    endpoint()?
        .with_headers([literal("x-tenant")])?
        .with_secret_headers(
            [McpHttpSecret::Bearer, McpHttpSecret::Header(api_key)],
            resolver(Vec::new()),
        )?;
    endpoint()?
        .with_secret_headers([McpHttpSecret::Header(AUTHORIZATION)], resolver(Vec::new()))?;
    Ok(())
}

#[test]
fn the_digest_covers_the_endpoint_but_not_secret_values_and_debug_hides_values() -> TestResult {
    let name = McpServerName::new("remote")?;
    let api_key = HeaderName::from_static("x-api-key");
    let spec =
        |url: &str, tenant: &'static str, token: &'static str| -> Result<McpServerSpec, McpError> {
            Ok(McpServerSpec::http(
                name.clone(),
                McpHttpEndpoint::new(url)?
                    .with_headers([(
                        HeaderName::from_static("x-tenant"),
                        HeaderValue::from_static(tenant),
                    )])?
                    .with_secret_headers(
                        [
                            McpHttpSecret::Bearer,
                            McpHttpSecret::Header(api_key.clone()),
                        ],
                        resolver(vec![
                            (McpHttpSecret::Bearer, token),
                            (McpHttpSecret::Header(api_key.clone()), token),
                        ]),
                    )?,
            ))
        };
    let base = spec("https://mcp.example.com/mcp", "acme", "tok-one")?;
    assert_eq!(
        base.definition_digest()?,
        spec("https://mcp.example.com/mcp", "acme", "tok-two")?.definition_digest()?
    );
    for edited in [
        spec("https://mcp.example.com/other", "acme", "tok-one")?,
        spec("https://mcp.example.com/mcp", "other", "tok-one")?,
        McpServerSpec::http(
            name.clone(),
            McpHttpEndpoint::new("https://mcp.example.com/mcp")?,
        ),
        McpServerSpec::stdio(name.clone(), "https://mcp.example.com/mcp", []),
    ] {
        assert_ne!(
            base.definition_digest()?,
            edited.definition_digest()?,
            "{edited:?}"
        );
    }
    let debug = format!("{base:?}");
    assert!(debug.contains("x-api-key"), "{debug}");
    assert!(
        !debug.contains("acme") && !debug.contains("tok-one"),
        "{debug}"
    );
    Ok(())
}

#[test]
fn secrets_resolve_into_sensitive_headers_exactly_once_per_slot() -> TestResult {
    let server = McpServerName::new("remote")?;
    let api_key = HeaderName::from_static("x-api-key");
    let slots = [
        McpHttpSecret::Bearer,
        McpHttpSecret::Header(api_key.clone()),
    ];
    let base = Client::new(Limits::default())?;
    let endpoint = McpHttpEndpoint::new("https://mcp.example.com/mcp")?;
    let client = endpoint
        .clone()
        .with_secret_headers(
            slots.clone(),
            resolver(vec![
                (McpHttpSecret::Bearer, "tok"),
                (McpHttpSecret::Header(api_key.clone()), "key"),
            ]),
        )?
        .client(&server, &base, Duration::from_secs(5))?;
    let headers = &client.inner.headers;
    assert_eq!(
        headers.get(AUTHORIZATION).map(HeaderValue::as_bytes),
        Some(&b"Bearer tok"[..])
    );
    assert!(headers.values().all(HeaderValue::is_sensitive));
    assert!(!format!("{headers:?}").contains("tok"));
    assert!(client.inner.http.address_policy().is_none());
    for wrong in [
        vec![(McpHttpSecret::Bearer, "tok")],
        vec![
            (McpHttpSecret::Bearer, "tok"),
            (McpHttpSecret::Bearer, "tok"),
        ],
        vec![
            (McpHttpSecret::Bearer, "tok\n"),
            (McpHttpSecret::Header(api_key.clone()), "key"),
        ],
    ] {
        let refused = endpoint
            .clone()
            .with_secret_headers(slots.clone(), resolver(wrong))?
            .client(&server, &base, Duration::from_secs(5));
        let error = refused.err().ok_or("resolution accepted")?;
        assert_eq!(error.kind(), McpErrorKind::Definition);
        assert!(!error.to_string().contains("tok"), "{error}");
    }
    Ok(())
}

async fn read_request(
    socket: &mut tokio::net::TcpStream,
) -> std::io::Result<(String, serde_json::Value)> {
    use tokio::io::AsyncReadExt as _;

    let mut request = Vec::new();
    loop {
        let mut byte = [0];
        socket.read_exact(&mut byte).await?;
        request.push(byte[0]);
        if request.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let length = String::from_utf8_lossy(&request)
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(str::trim)
                .map(str::to_owned)
        })
        .map(|length| length.parse::<usize>().map_err(std::io::Error::other))
        .transpose()?
        .unwrap_or_default();
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await?;
    Ok((
        String::from_utf8(request).map_err(std::io::Error::other)?,
        if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body).map_err(std::io::Error::other)?
        },
    ))
}

async fn reply(
    socket: &mut tokio::net::TcpStream,
    status: u16,
    media: &str,
    body: &[u8],
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    socket.write_all(format!(
        "HTTP/1.1 {status} Reply\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ).as_bytes()).await?;
    socket.write_all(body).await
}

#[tokio::test]
async fn legacy_400_probe_rejections_fall_back_unless_the_body_signals_modern_discovery()
-> TestResult {
    use crate::mcp::surface::client::Peer;
    use serde_json::json;
    use tokio::io::AsyncWriteExt as _;
    use tokio::time::Instant;

    for (body, media, fallback) in [
        (br#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"Bad Request: Server not initialized"},"id":null}"#.as_slice(), None, true),
        (br#"{"jsonrpc":"2.0","id":"server-error","error":{"code":-32600,"message":"Bad Request: Missing session ID"}}"#, Some("application/json"), true),
        (br#"{"jsonrpc":"2.0","id":0,"result":{"supportedVersions":[],"resultType":"invalid"}}"#, Some("text/plain"), false),
        (br#"{"supportedVersions":null}"#, Some("application/json"), false),
        (br#"{"jsonrpc":"2.0","id":0,"error":{"code":-32600,"message":"ambiguous rejection"},"supportedVersions":[]}"#, Some("application/json"), false),
        (br#"{"jsonrpc":"2.0","id":0,"error":{"code":-32020,"message":"header mismatch"}}"#, None, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let client = McpHttpEndpoint::new(&url)?.client(
            &McpServerName::new("remote")?, &Client::new(Limits::default())?, Duration::from_secs(5),
        )?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (_, discovery) = read_request(&mut socket).await?;
            assert_eq!(discovery["method"], "server/discover");
            assert_eq!(discovery["id"], 0);
            if let Some(media) = media {
                reply(&mut socket, 400, media, body).await?;
            } else {
                socket.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await?;
                socket.write_all(body).await?;
            }
            if fallback {
                let (mut socket, _) = listener.accept().await?;
                let (_, request) = read_request(&mut socket).await?;
                assert_eq!(request["method"], "initialize");
                let body = json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}
                }});
                reply(&mut socket, 200, "application/json", body.to_string().as_bytes()).await?;
                let (mut socket, _) = listener.accept().await?;
                let (_, request) = read_request(&mut socket).await?;
                assert_eq!(request["method"], "notifications/initialized");
                reply(&mut socket, 202, "application/json", b"").await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let mut peer = Peer::http(client, Budget::default(), std::path::Path::new("/work"));
        let result = peer.negotiate(Instant::now() + Duration::from_secs(5)).await;
        if fallback {
            result?;
            assert_eq!(peer.version(), Some("2025-06-18"));
        } else {
            assert!(matches!(result, Err(WireError::Http(McpHttpError::Status(StatusCode::BAD_REQUEST)) | WireError::Peer(_))));
        }
        server.await??;
    }
    Ok(())
}

#[tokio::test]
async fn mismatched_response_protocol_version_cannot_settle_the_call() -> TestResult {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let client = McpHttpEndpoint::new(&url)?.client(
        &McpServerName::new("remote")?,
        &Client::new(Limits::default())?,
        Duration::from_secs(5),
    )?;
    let server = async {
        let (mut socket, _) = listener.accept().await?;
        read_request(&mut socket).await?;
        let answer = br#"{"jsonrpc":"2.0","id":42,"result":{}}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len()).as_bytes()).await?;
        socket.write_all(answer).await
    };
    let (result, server) = tokio::join!(call_post(client, Some("synthetic-session")), server);
    server?;
    assert!(matches!(result, Err(WireError::Protocol)));
    Ok(())
}

#[tokio::test]
async fn refused_required_callback_retires_and_deletes_the_legacy_session() -> TestResult {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let client = McpHttpEndpoint::new(&url)?.client(
        &McpServerName::new("remote")?,
        &Client::new(Limits::default())?,
        Duration::from_secs(5),
    )?;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        read_request(&mut stream).await?;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"peer-ping\",\"method\":\"ping\"}\n\n").await?;

        let (mut socket, _) = listener.accept().await?;
        let (head, callback) = read_request(&mut socket).await?;
        assert!(head.starts_with("POST /mcp "));
        assert_eq!(callback["id"], "peer-ping");
        assert_eq!(callback["result"], serde_json::json!({}));
        reply(&mut socket, 500, "text/plain", b"callback refused").await?;

        let (mut socket, _) = listener.accept().await?;
        let (head, _) = read_request(&mut socket).await?;
        assert!(head.starts_with("DELETE /mcp "));
        let head = head.to_ascii_lowercase();
        assert!(head.contains("mcp-session-id: synthetic-session\r\n"));
        assert!(head.contains("mcp-protocol-version: 2025-11-25\r\n"));
        reply(&mut socket, 204, "text/plain", b"").await?;
        drop(stream);
        listener.into_std()
    });
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(5),
            call_post(client, Some("synthetic-session"))
        )
        .await?,
        Err(WireError::Http(McpHttpError::StreamEnded))
    ));
    let listener = tokio::time::timeout(Duration::from_secs(5), server).await???;
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[tokio::test]
async fn configured_streamable_endpoint_negotiates_only_pinned_revisions() -> TestResult {
    use crate::mcp::surface::client::Peer;
    use crate::mcp::surface::protocol::{MODERN, Tools};
    use plakous_model::CancellationToken;
    use serde_json::json;
    use tokio::time::Instant;

    for version in [
        "2025-11-25",
        "2025-06-18",
        "2025-03-26",
        "2024-11-05",
        MODERN,
        "2099-01-01",
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp?fake=1", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (head, req) = read_request(&mut socket).await?;
            let head = head.to_ascii_lowercase();
            assert!(head.starts_with("post /mcp?fake=1 http/1.1\r\n"));
            assert!(head.contains("mcp-protocol-version: 2026-07-28\r\n"));
            assert!(head.contains("mcp-method: server/discover\r\n"));
            assert_eq!(
                req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
                MODERN
            );
            assert_eq!(
                req["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
                "plakous"
            );
            assert_eq!(
                req["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["roots"]["listChanged"],
                false
            );
            let id = &req["id"];
            if version == MODERN {
                let body = json!({"jsonrpc":"2.0","id":id,"result":{
                    "resultType":"complete","supportedVersions":[MODERN],"ttlMs":0,"cacheScope":"private","capabilities":{}
                }});
                reply(
                    &mut socket,
                    200,
                    "APPLICATION/JSON; charset=utf-8",
                    body.to_string().as_bytes(),
                )
                .await?;
            } else {
                reply(&mut socket, 405, "text/plain", b"legacy endpoint").await?;
                let (mut socket, _) = listener.accept().await?;
                let (_, req) = read_request(&mut socket).await?;
                assert_eq!(req["method"], "initialize");
                assert_eq!(req["params"]["protocolVersion"], "2025-11-25");
                let body = json!({"jsonrpc":"2.0","id":req["id"],"result":{
                    "protocolVersion":version,"capabilities":{},"serverInfo":{"name":"fake","version":"1"}
                }});
                reply(
                    &mut socket,
                    200,
                    "application/json",
                    body.to_string().as_bytes(),
                )
                .await?;
                if version == "2099-01-01" {
                    return Ok::<(), std::io::Error>(());
                }
                let (mut socket, _) = listener.accept().await?;
                let (head, req) = read_request(&mut socket).await?;
                assert!(
                    head.to_ascii_lowercase()
                        .contains(&format!("mcp-protocol-version: {version}\r\n"))
                );
                assert_eq!(req["method"], "notifications/initialized");
                reply(&mut socket, 204, "application/json", b"").await?;
            }
            let (mut socket, _) = listener.accept().await?;
            let (head, req) = read_request(&mut socket).await?;
            let head = head.to_ascii_lowercase();
            assert!(head.contains(&format!("mcp-protocol-version: {version}\r\n")));
            assert!(!head.contains("mcp-session-id:"));
            assert!(!head.contains("last-event-id:"));
            assert_eq!(req["method"], "tools/list");
            let body = json!({"jsonrpc":"2.0","id":req["id"],"result":{"tools":[]}});
            let event = format!("id: priming\r\ndata:\r\n\r\ndata: {body}\r\n\r\n").into_bytes();
            reply(&mut socket, 200, "TEXT/EVENT-STREAM", &event).await
        });
        let client = McpHttpEndpoint::new(&url)?.client(
            &McpServerName::new("remote")?,
            &Client::new(Limits::default())?,
            Duration::from_secs(5),
        )?;
        let mut peer = Peer::http(client, Budget::default(), std::path::Path::new("/work"));
        let deadline = Instant::now() + Duration::from_secs(5);
        if version == "2099-01-01" {
            assert!(matches!(
                peer.negotiate(deadline).await,
                Err(WireError::Protocol)
            ));
        } else {
            peer.negotiate(deadline).await?;
            assert_eq!(peer.version(), Some(version));
            let reply: Tools = peer
                .request(
                    "tools/list",
                    Params::default(),
                    deadline,
                    &CancellationToken::new(),
                    None,
                    None,
                )
                .await?;
            assert!(reply.tools.is_empty());
            peer.close().await;
        }
        server.await??;
    }
    Ok(())
}

#[tokio::test]
async fn transport_accepts_a_complete_sse_terminal_but_not_truncated_eof_or_deceptive_media()
-> TestResult {
    let event = b"data: {\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{}}\n";
    let mut terminal = event.to_vec();
    terminal.extend_from_slice(b"\ndata: \xff\n\n");
    for (status, media, body, accepted) in [
        (200, "text/event-stream", terminal.as_slice(), true),
        (200, "text/event-stream", event.as_slice(), false),
        (200, "text/event-stream-invalid", terminal.as_slice(), false),
        (
            200,
            "application/json-invalid",
            br#"{"jsonrpc":"2.0","id":42,"result":{}}"#,
            false,
        ),
        (
            202,
            "application/json",
            br#"{"jsonrpc":"2.0","id":42,"result":{}}"#,
            false,
        ),
        (204, "application/json", b"", false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let client = McpHttpEndpoint::new(&url)?.client(
            &McpServerName::new("remote")?,
            &Client::new(Limits::default())?,
            Duration::from_secs(5),
        )?;
        let server = async {
            let (mut socket, _) = listener.accept().await?;
            read_request(&mut socket).await?;
            reply(&mut socket, status, media, body).await
        };
        let (result, server) = tokio::join!(call_post(client, None), server);
        server?;
        assert_eq!(result.is_ok(), accepted, "{status} {media}");
    }
    Ok(())
}

#[tokio::test]
async fn cancelling_modern_http_closes_the_request_without_a_control_post() -> TestResult {
    use crate::mcp::surface::client::Peer;
    use crate::mcp::surface::protocol::{MODERN, Tools};
    use plakous_model::CancellationToken;
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::time::Instant;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let client = McpHttpEndpoint::new(&url)?.client(
        &McpServerName::new("remote")?,
        &Client::new(Limits::default())?,
        Duration::from_secs(5),
    )?;
    let signal = CancellationToken::new();
    let server = {
        let signal = signal.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let (_, discovery) = read_request(&mut socket).await?;
            let discovery = json!({"jsonrpc":"2.0","id":discovery["id"],"result":{
                "resultType":"complete","supportedVersions":[MODERN],"ttlMs":0,"cacheScope":"private","capabilities":{}
            }});
            reply(
                &mut socket,
                200,
                "application/json",
                discovery.to_string().as_bytes(),
            )
            .await?;
            let (mut socket, _) = listener.accept().await?;
            let (_, request) = read_request(&mut socket).await?;
            assert_eq!(request["method"], "tools/list");
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: started\n\n").await?;
            signal.cancel();
            assert!(match socket.read(&mut [0]).await {
                Ok(count) => count == 0,
                Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
            });
            listener.into_std()
        })
    };
    let mut peer = Peer::http(client, Budget::default(), std::path::Path::new("/work"));
    let deadline = Instant::now() + Duration::from_secs(5);
    peer.negotiate(deadline).await?;
    let result: Result<Tools, _> = peer
        .request(
            "tools/list",
            Params::default(),
            deadline,
            &signal,
            None,
            None,
        )
        .await;
    assert!(matches!(result, Err(WireError::Cancelled { sent: true })));
    peer.close().await;
    let listener = tokio::time::timeout(Duration::from_secs(5), server).await???;
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    Ok(())
}

async fn padded_response(
    status: u16,
    padding: usize,
    content_length: bool,
) -> Result<Result<Reply, WireError>, Box<dyn Error>> {
    use tokio::io::AsyncWriteExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        read_request(&mut socket).await?;
        let reply = if status == 200 {
            r#"{"jsonrpc":"2.0","id":42,"result":{}}"#
        } else {
            r#"{"jsonrpc":"2.0","id":42,"error":{"code":-32603,"message":"failed"}}"#
        };
        let length = if content_length {
            format!("Content-Length: {}\r\n", padding + reply.len())
        } else {
            String::new()
        };
        socket.write_all(format!("HTTP/1.1 {status} Reply\r\nContent-Type: application/json\r\n{length}Connection: close\r\n\r\n").as_bytes()).await?;
        let chunk = vec![b' '; 64 * 1024];
        let mut remaining = padding;
        while remaining > 0 {
            let size = remaining.min(chunk.len());
            if socket.write_all(&chunk[..size]).await.is_err() {
                return Ok::<_, std::io::Error>(());
            }
            remaining -= size;
        }
        // A limit rejection may close the socket before this last write.
        let _ = socket.write_all(reply.as_bytes()).await;
        Ok(())
    });
    let client = McpHttpEndpoint::new(&url)?.client(
        &McpServerName::new("remote")?,
        &Client::new(Limits::default())?,
        Duration::from_secs(30),
    )?;
    let result = call_post(client, None).await;
    server.await??;
    Ok(result)
}

#[tokio::test]
async fn custom_http_limits_preserve_large_json_and_correlated_errors() -> TestResult {
    assert!(padded_response(200, 17 * 1024 * 1024, true).await?.is_ok());
    assert!(matches!(
        padded_response(500, 128 * 1024, false).await?,
        Err(WireError::Peer(_))
    ));
    Ok(())
}

#[tokio::test]
async fn custom_http_rejects_oversized_declared_and_streamed_bodies() -> TestResult {
    for content_length in [true, false] {
        for status in [200, 500] {
            let result =
                padded_response(status, MAX_RESPONSE_BODY_BYTES + 1, content_length).await?;
            assert!(matches!(
                result,
                Err(WireError::Http(McpHttpError::Transport(failure)))
                    if failure.kind() == ErrorKind::LimitExceeded(plakous_providers::transport::LimitKind::ResponseBodyBytes)
            ));
        }
    }
    Ok(())
}

#[test]
fn http_failures_classify_by_what_the_server_can_have_done() -> TestResult {
    let failure = |transmission, kind| {
        McpHttpError::Transport(Failure::for_classifier_test(
            Phase::Connect,
            transmission,
            kind,
        ))
    };
    for (error, expected) in [
        (
            McpHttpError::Status(StatusCode::UNAUTHORIZED),
            HttpRefusal::Credentials(StatusCode::UNAUTHORIZED),
        ),
        (
            McpHttpError::Status(StatusCode::FORBIDDEN),
            HttpRefusal::Credentials(StatusCode::FORBIDDEN),
        ),
        (
            McpHttpError::Status(StatusCode::BAD_GATEWAY),
            HttpRefusal::Unknown,
        ),
        (
            failure(TransmissionFact::NotStarted, ErrorKind::Io),
            HttpRefusal::NotSent,
        ),
        (
            failure(TransmissionFact::NotStarted, ErrorKind::AddressRefused),
            HttpRefusal::NotSent,
        ),
        (
            failure(TransmissionFact::MayHaveTransmitted, ErrorKind::Io),
            HttpRefusal::Unknown,
        ),
        (McpHttpError::Request, HttpRefusal::NotSent),
    ] {
        assert_eq!(classify(&WireError::Http(error)), Some(expected));
    }
    assert_eq!(classify(&WireError::Closed), None);
    let text = credentials_text(&McpServerName::new("remote")?, StatusCode::UNAUTHORIZED);
    assert!(
        text.contains("HTTP 401") && text.contains("bearer token"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn http_400_accepts_only_a_correlated_json_rpc_error() -> TestResult {
    use tokio::io::AsyncWriteExt as _;
    for (status, content_type, session) in [
        (400, "application/json", None),
        (500, "application/json", None),
        (400, "Application/JSON; charset=utf-8", None),
        (400, "text/plain", None),
        (404, "application/json", Some("existing-session")),
        (404, "text/plain", Some("existing-session")),
    ] {
        for (reply, definite) in [
            (
                serde_json::json!({"jsonrpc":"2.0","id":42,"error":{"code":-32021,"message":"elicitation capability missing"}}),
                true,
            ),
            (
                serde_json::json!({"jsonrpc":"2.0","id":43,"error":{"code":-32021,"message":"wrong request"}}),
                false,
            ),
            (
                serde_json::json!({"jsonrpc":"2.0","id":null,"error":{"code":-32021,"message":"uncorrelated"}}),
                false,
            ),
            (
                serde_json::json!({"jsonrpc":"2.0","id":42,"result":{}}),
                false,
            ),
            (
                serde_json::json!({"jsonrpc":"2.0","error":{"code":-32021,"message":"missing id"}}),
                false,
            ),
            (
                serde_json::json!({"jsonrpc":"2.0","id":42,"result":{},"error":{"code":-32021,"message":"ambiguous envelope"}}),
                false,
            ),
            (serde_json::json!({"error":"malformed"}), false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/mcp", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await?;
                read_request(&mut socket).await?;
                let reply = reply.to_string();
                socket.write_all(format!("HTTP/1.1 {status} Error\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await
            });
            let client = McpHttpEndpoint::new(&url)?.client(
                &McpServerName::new("remote")?,
                &Client::new(Limits::default())?,
                Duration::from_secs(5),
            )?;
            let answer = call_post(client, session).await;
            if definite && content_type != "text/plain" {
                let Err(WireError::Peer(error)) = answer else {
                    return Err("expected correlated JSON-RPC error".into());
                };
                assert_eq!(error.message, "elicitation capability missing");
            } else if status == 404 && session.is_some() {
                assert!(matches!(
                    answer,
                    Err(WireError::Http(McpHttpError::SessionExpired))
                ));
            } else {
                assert!(
                    answer.is_err(),
                    "uncertain HTTP response must remain unknown"
                );
            }
            server.await??;
        }
    }
    Ok(())
}

async fn call_post(
    client: PlakousStreamableClient,
    session: Option<&'static str>,
) -> Result<Reply, WireError> {
    let budget = Budget::default();
    let http = Arc::new(Http::new(
        client,
        budget.clone(),
        String::from("file:///work"),
    ));
    let version = session.map(|session| {
        http.start_legacy("2025-11-25", Some(HeaderValue::from_static(session)));
        "2025-11-25"
    });
    let id = 42;
    let method = "tools/call";
    let params = Params {
        name: Some("test"),
        ..Params::default()
    };
    let bytes = budget.encode(&RpcRequest::new(id, method, params, version, false))?;
    http.post(
        bytes,
        Exchange {
            id,
            method,
            params: &params,
            version,
            routing: None,
            progress: None,
            sent: &AtomicBool::new(false),
            cancel: &plakous_model::CancellationToken::new(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        },
    )
    .await
}
