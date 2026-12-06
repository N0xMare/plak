#![allow(clippy::unwrap_used, reason = "offline fixture assertions")]

//! Gateway conformance over a bound HTTP port with Fetch-style chunks and failures.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::stream;
use plakous_model::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind,
};
use plakous_providers::gateway::protocol::{
    ERROR_HEADER, Endpoint, GatewayAccount, KEY_HEADER, PROTOCOL_VERSION,
    RELAY_FRAMES_CONTENT_TYPE, RELAY_REQUEST_CONTENT_TYPE, SUPPORTED_VERSIONS, VersionsReply, call,
    envelope,
    frame::{Data, Frame, Head, RelayEnd, WireFailureKind, WirePhase, WireTransmission},
    refusal::{GatewayRefusal, RefusalBody},
};
use plakous_providers::transport::{
    Bytes, Client, ErrorKind, Failure, HeaderMap, HeaderName, HeaderValue, LimitKind, Limits,
    Method, Origin, Phase, Request, SensitiveBytes, StatusCode, TransmissionFact,
    relay::{GatewayEndpoint, MAX_FENCE_REPREPARATIONS, RelayCallError, RelayClient},
};

use super::FixtureGateway;
use super::service::{ACCOUNT, GENERATION, LOGICAL};
use super::tests::{api_request, control, facts, placeholder};
use plakous_providers::gateway::protocol::resume::Cancelled;
use plakous_providers::gateway::protocol::resume::{
    Attach, CURSOR_HEADER, RelayTransmission, Transmission,
};
use plakous_providers::transport::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const CALLER_KEY: &str = "fixture-caller-key";

#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<Result<HttpResponse, HttpTransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
    cancel_on_relay: Mutex<Option<CancellationToken>>,
}

impl HttpTransport for Script {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        if request.url().ends_with("/v3/relay")
            && let Some(token) = self.cancel_on_relay.lock().unwrap().take()
        {
            token.cancel();
        }
        self.requests.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front().unwrap();
        Box::pin(async move { reply })
    }
}

impl Script {
    fn caller(self: &Arc<Self>, limits: Limits) -> TestResult<Client> {
        let relay = RelayClient::with_http_transport(self.clone(), caller_key())?;
        Ok(Client::new_http1(limits)?.with_relay(Arc::new(relay)))
    }

    fn push(&self, reply: Result<HttpResponse, HttpTransportError>) {
        self.replies.lock().unwrap().push_back(reply);
    }

    fn versions(&self) -> TestResult {
        self.push(Ok(reply(
            200,
            vec![],
            vec![call::encode(&VersionsReply {
                versions: SUPPORTED_VERSIONS.to_vec(),
                instance: facts()?.instance,
            })?],
        )));
        Ok(())
    }

    fn refusal(&self, gateway_error: GatewayRefusal) -> TestResult {
        self.push(Ok(reply(
            gateway_error.http_status(),
            vec![(ERROR_HEADER, gateway_error.code().as_bytes().to_vec())],
            vec![call::encode(&RefusalBody { gateway_error })?],
        )));
        Ok(())
    }

    fn envelopes(&self) -> TestResult<Vec<envelope::RelayEnvelope>> {
        let requests = self.requests.lock().unwrap();
        assert!(requests.iter().all(key_matches));
        assert_eq!(requests[0].method(), "GET");
        assert_eq!(requests[0].url(), "http://gateway.invalid/versions");
        assert_eq!(requests[0].body_bytes(), b"");
        requests
            .iter()
            .skip(1)
            .map(|req| {
                assert_eq!(req.method(), "POST");
                assert_eq!(
                    req.url(),
                    format!(
                        "http://gateway.invalid{}",
                        Endpoint::Relay.path(PROTOCOL_VERSION)
                    )
                );
                assert!(
                    req.headers()
                        .iter()
                        .any(|(name, value)| name == "content-type"
                            && value == RELAY_REQUEST_CONTENT_TYPE.as_bytes())
                );
                let (wire, body) = envelope::decode_request(req.body_bytes())?;
                assert_eq!(body, b"{}");
                assert_eq!(wire.account.as_str(), ACCOUNT);
                assert_eq!(wire.method, "POST");
                assert_eq!(wire.url, format!("{LOGICAL}/v1/messages"));
                assert!(wire.custodied_names().eq(["authorization"]));
                Ok(wire)
            })
            .collect()
    }
}

fn key_matches(request: &HttpRequest) -> bool {
    request
        .headers()
        .iter()
        .filter(|(name, _)| name == KEY_HEADER)
        .map(|(_, value)| value.as_slice())
        .eq([CALLER_KEY.as_bytes()])
}

fn caller_key() -> SensitiveBytes {
    SensitiveBytes::new(CALLER_KEY.as_bytes().to_vec())
}

fn reply(code: u16, headers: Vec<(&str, Vec<u8>)>, chunks: Vec<Vec<u8>>) -> HttpResponse {
    let headers = headers
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    HttpResponse::new(
        code,
        headers,
        Box::pin(stream::iter(chunks.into_iter().map(Ok))),
    )
}

fn frame_reply(chunks: Vec<Vec<u8>>) -> HttpResponse {
    reply(
        200,
        vec![(
            "content-type",
            RELAY_FRAMES_CONTENT_TYPE.as_bytes().to_vec(),
        )],
        chunks,
    )
}

fn live_script() -> TestResult<Arc<Script>> {
    let port = Arc::new(Script::default());
    port.versions()?;
    let instance = facts()?.instance;
    port.push(Ok(reply(
        200,
        vec![],
        vec![call::encode(&Transmission {
            id: instance.clone(),
            instance,
        })?],
    )));
    Ok(port)
}

#[tokio::test]
async fn live_reattach_discards_partial_frames_and_never_resends_the_relay() -> TestResult {
    let head = Frame::Head(Head {
        status: 200,
        headers: vec![],
    })
    .encode()?;
    let data = Frame::Data(Data {
        seq: 0,
        offset: 0,
        bytes: b"provider output".to_vec(),
    })
    .encode()?;
    let end = Frame::End(RelayEnd::Complete {}).encode()?;
    for split in 0..data.len() {
        let port = live_script()?;
        let first = [&head[..], &data[..split]].concat();
        port.push(Ok(frame_reply(
            first.chunks(3).map(<[u8]>::to_vec).collect(),
        )));
        let resumed = [&data[..], &end[..]].concat();
        port.push(Ok(reply(
            200,
            vec![
                (
                    "content-type",
                    RELAY_FRAMES_CONTENT_TYPE.as_bytes().to_vec(),
                ),
                (CURSOR_HEADER, head.len().to_string().into_bytes()),
            ],
            resumed.chunks(2).map(<[u8]>::to_vec).collect(),
        )));
        let response = port
            .caller(Limits::default())?
            .execute(request()?, control().with_resumable_relay())
            .await?;
        let mut body = response.into_body();
        assert_eq!(
            body.next_chunk().await.transpose()?.as_deref(),
            Some(&b"provider output"[..])
        );
        assert!(body.next_chunk().await.is_none());
        let requests = port.requests.lock().unwrap();
        let suffixes: Vec<_> = requests
            .iter()
            .map(|request| {
                request
                    .url()
                    .strip_prefix("http://gateway.invalid")
                    .unwrap()
            })
            .collect();
        assert_eq!(
            suffixes,
            ["/versions", "/v3/reserve", "/v3/relay", "/v3/attach"]
        );
        let attach: Attach = call::decode(requests[3].body_bytes())?;
        assert_eq!(attach.cursor, head.len() as u64);
    }
    Ok(())
}

#[tokio::test]
async fn new_bound_client_attaches_only_to_the_recorded_transmission() -> TestResult {
    use plakous_providers::transport::relay::RelayBodyFrame;
    let port = Arc::new(Script::default());
    let facts = facts()?;
    let locator = RelayTransmission {
        protocol: PROTOCOL_VERSION,
        transmission: Transmission {
            instance: facts.instance.clone(),
            id: facts.instance.clone(),
        },
        account: GatewayAccount::new(ACCOUNT)?,
        expected: facts.expected_fence().ok_or("fence")?,
        operation: facts.instance,
        attempt: 0,
        deadline_unix_ms: u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis(),
        )? + 10_000,
    };
    let wire = [
        Frame::Head(Head {
            status: 200,
            headers: vec![],
        })
        .encode()?,
        Frame::Data(Data {
            seq: 0,
            offset: 0,
            bytes: b"old response".to_vec(),
        })
        .encode()?,
        Frame::End(RelayEnd::Complete {}).encode()?,
    ]
    .concat();
    port.push(Ok(reply(
        200,
        vec![
            (
                "content-type",
                RELAY_FRAMES_CONTENT_TYPE.as_bytes().to_vec(),
            ),
            (CURSOR_HEADER, b"0".to_vec()),
        ],
        wire.chunks(3).map(<[u8]>::to_vec).collect(),
    )));
    let client = RelayClient::with_http_transport(port.clone(), caller_key())?;
    let mut response = client
        .attach_transmission(&locator, &Limits::default(), control())
        .await?;
    let Some(Ok(RelayBodyFrame::Data(data))) = response.next_frame().await else {
        return Err("reattachment omitted the original body".into());
    };
    assert_eq!(data, b"old response"[..]);
    assert!(response.next_frame().await.is_none());
    let requests = port.requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        return Err("expected one attach only".into());
    };
    assert!(key_matches(request));
    assert!(request.url().ends_with("/v3/attach"));
    let attach: Attach = call::decode(request.body_bytes())?;
    assert_eq!(attach.cursor, 0);
    assert!(attach.transmission == locator.transmission);
    Ok(())
}

#[tokio::test]
async fn exhausted_attach_does_not_turn_missing_end_or_submission_into_unsent() -> TestResult {
    for (post, phase) in [
        (Ok(frame_reply(vec![])), Phase::ResponseHead),
        (
            Err(HttpTransportError::new(
                HttpTransportErrorKind::Exchange,
                "lost",
            )),
            Phase::RequestWriteOrResponseHead,
        ),
    ] {
        let port = live_script()?;
        port.push(post);
        port.refusal(GatewayRefusal::ScopeDenied {})?;
        let error = port
            .caller(Limits::default())?
            .execute(request()?, control().with_resumable_relay())
            .await
            .unwrap_err();
        assert_eq!(error.phase(), phase);
        assert_eq!(error.transmission(), TransmissionFact::MayHaveTransmitted);
        assert_eq!(port.requests.lock().unwrap().len(), 4);
    }
    let port = live_script()?;
    port.push(Ok(frame_reply(vec![head_data(3)?])));
    port.refusal(GatewayRefusal::ScopeDenied {})?;
    let mut body = port
        .caller(Limits::default())?
        .execute(request()?, control().with_resumable_relay())
        .await?
        .into_body();
    assert_eq!(
        body.next_chunk().await.transpose()?.as_deref(),
        Some(&b"xxx"[..])
    );
    let error = body.next_chunk().await.unwrap().unwrap_err();
    assert_eq!(error.phase(), Phase::ResponseBody);
    assert_eq!(error.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(port.requests.lock().unwrap().len(), 4);
    Ok(())
}

#[tokio::test]
async fn bound_custody_refuses_v2_before_sending_a_call() -> TestResult {
    let port = Arc::new(Script::default());
    port.push(Ok(reply(
        200,
        vec![],
        vec![call::encode(&VersionsReply {
            versions: vec![2],
            instance: facts()?.instance,
        })?],
    )));
    let relay = RelayClient::with_http_transport(port.clone(), caller_key())?;
    assert_eq!(
        relay.version(&control()).await,
        Err(RelayCallError::VersionMismatch { supported: vec![2] })
    );
    assert_eq!(port.requests.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn attach_hop_errors_back_off_without_repeating_the_relay() -> TestResult {
    use std::time::Duration;

    let port = live_script()?;
    for _ in 0..2 {
        port.push(Err(HttpTransportError::new(
            HttpTransportErrorKind::Exchange,
            "fixture exchange failed",
        )));
    }
    let head = Frame::Head(Head {
        status: 200,
        headers: vec![],
    })
    .encode()?;
    port.push(Ok(reply(
        200,
        vec![
            (
                "content-type",
                RELAY_FRAMES_CONTENT_TYPE.as_bytes().to_vec(),
            ),
            (CURSOR_HEADER, b"0".to_vec()),
        ],
        vec![head, Frame::End(RelayEnd::Complete {}).encode()?],
    )));
    let client = port.caller(Limits::default())?;
    let exchange = client.execute(request()?, control().with_resumable_relay());
    tokio::pin!(exchange);
    std::future::poll_fn(|cx| {
        assert!(exchange.as_mut().poll(cx).is_pending());
        if port.requests.lock().unwrap().len() >= 4 {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    assert_eq!(port.requests.lock().unwrap().len(), 4);
    tokio::time::advance(Duration::from_millis(24)).await;
    std::future::poll_fn(|cx| {
        assert!(exchange.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(port.requests.lock().unwrap().len(), 4);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(exchange.await?.into_body().next_chunk().await.is_none());
    let requests = port.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[2].url().ends_with("/v3/relay"));
    assert!(
        requests[3..]
            .iter()
            .all(|req| req.url().ends_with("/v3/attach"))
    );
    Ok(())
}

#[tokio::test]
async fn only_delivered_unclaimed_cancel_proof_marks_ambiguous_submission_unsent() -> TestResult {
    for (proof, expected) in [
        (Some(Cancelled::NotStarted), TransmissionFact::NotStarted),
        (
            Some(Cancelled::Claimed),
            TransmissionFact::MayHaveTransmitted,
        ),
        (None, TransmissionFact::MayHaveTransmitted),
    ] {
        let port = live_script()?;
        let control = control().with_resumable_relay();
        *port.cancel_on_relay.lock().unwrap() = Some(control.cancellation().clone());
        let loss = || HttpTransportError::new(HttpTransportErrorKind::Exchange, "lost");
        port.push(Err(loss()));
        port.push(match proof {
            Some(proof) => Ok(reply(
                200,
                vec![("content-type", b"application/json".to_vec())],
                vec![call::encode(&proof)?],
            )),
            None => Err(loss()),
        });
        let error = port
            .caller(Limits::default())?
            .execute(request()?, control)
            .await
            .unwrap_err();
        assert_eq!(error.transmission(), expected);
        let requests = port.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].url().ends_with("/v3/cancel"));
    }
    Ok(())
}

fn request() -> TestResult<Request> {
    api_request(Origin::parse(LOGICAL)?, placeholder()?)
}

fn head_data(size: usize) -> TestResult<Vec<u8>> {
    let mut bytes = Frame::Head(Head {
        status: 307,
        headers: vec![],
    })
    .encode()?;
    bytes.extend(
        Frame::Data(Data {
            seq: 0,
            offset: 0,
            bytes: vec![b'x'; size],
        })
        .encode()?,
    );
    Ok(bytes)
}

async fn read_body(client: &Client, request: Request) -> TestResult<(StatusCode, Bytes)> {
    let response = client.execute(request, control()).await?;
    let status = response.status();
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next_chunk().await {
        bytes.extend_from_slice(&chunk?);
    }
    Ok((status, Bytes::from(bytes)))
}

async fn failure(client: &Client, exact_fence: bool) -> TestResult<Failure> {
    let control = if exact_fence {
        control().with_exact_fence()
    } else {
        control()
    };
    client
        .execute(request()?, control)
        .await
        .err()
        .ok_or_else(|| "relay unexpectedly succeeded".into())
}

#[tokio::test]
async fn json_calls_share_the_negotiated_version_and_caller_key() -> TestResult {
    let port = Arc::new(Script::default());
    port.versions()?;
    port.push(Ok(reply(200, vec![], vec![b"{}".to_vec()])));
    port.refusal(GatewayRefusal::ScopeDenied {})?;
    port.push(Ok(reply(503, vec![], vec![])));
    let relay = RelayClient::with_http_transport(port.clone(), caller_key())?;
    let control = control().with_fresh_connection(true);
    assert_eq!(
        relay
            .call(Endpoint::Facts, b"{\"accounts\":[]}".to_vec(), &control)
            .await?,
        b"{}"
    );
    assert_eq!(
        relay
            .call(Endpoint::Refresh, b"{}".to_vec(), &control)
            .await,
        Err(RelayCallError::Refused(GatewayRefusal::ScopeDenied {}))
    );
    let error = relay
        .call(Endpoint::Refresh, b"{}".to_vec(), &control)
        .await;
    assert!(matches!(error, Err(RelayCallError::Transport(failure))
        if failure.phase() == Phase::ResponseHead
        && failure.transmission() == TransmissionFact::MayHaveTransmitted
        && failure.kind() == ErrorKind::InvalidResponse));
    let requests = port.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(key_matches));
    assert_eq!(requests[0].url(), "http://gateway.invalid/versions");
    for (request, endpoint) in
        requests[1..]
            .iter()
            .zip([Endpoint::Facts, Endpoint::Refresh, Endpoint::Refresh])
    {
        assert_eq!(request.method(), "POST");
        assert_eq!(
            request.url(),
            format!("http://gateway.invalid{}", endpoint.path(PROTOCOL_VERSION))
        );
        assert!(
            request
                .headers()
                .iter()
                .any(|(name, value)| name == "content-type" && value == b"application/json")
        );
    }
    assert_eq!(requests[1].body_bytes(), b"{\"accounts\":[]}");
    Ok(())
}

#[tokio::test]
async fn arbitrary_splits_keep_the_upstream_status_and_require_end() -> TestResult {
    let port = Arc::new(Script::default());
    port.versions()?;
    let mut bytes = head_data(12)?;
    let end = Frame::End(RelayEnd::Complete {}).encode()?;
    bytes.extend_from_slice(&end);
    for width in [1, 2, 5, 17, bytes.len()] {
        port.push(Ok(frame_reply(
            bytes.chunks(width).map(<[u8]>::to_vec).collect(),
        )));
    }
    port.push(Ok(frame_reply(vec![head_data(12)?])));
    let client = port.caller(Limits::default())?;
    for _ in 0..5 {
        assert_eq!(
            read_body(&client, request()?).await?,
            (
                StatusCode::TEMPORARY_REDIRECT,
                Bytes::from_static(b"xxxxxxxxxxxx")
            )
        );
    }
    let response = client.execute(request()?, control()).await?;
    let mut body = response.into_body();
    assert!(body.next_chunk().await.transpose()?.is_some());
    let result = body.next_chunk().await.transpose();
    assert!(
        matches!(result, Err(f) if f.kind() == ErrorKind::Protocol && f.transmission() == TransmissionFact::MayHaveTransmitted)
    );
    assert_eq!(port.envelopes()?.len(), 6);
    Ok(())
}

#[tokio::test]
async fn coalesced_fetch_chunks_are_bounded_by_wire_and_upstream_limits() -> TestResult {
    use plakous_providers::gateway::protocol::frame::MAX_DATA_BYTES;

    let port = Arc::new(Script::default());
    port.versions()?;
    let mut bytes = head_data(MAX_DATA_BYTES)?;
    bytes.extend(
        Frame::Data(Data {
            seq: 1,
            offset: u64::try_from(MAX_DATA_BYTES)?,
            bytes: vec![b'x'; MAX_DATA_BYTES],
        })
        .encode()?,
    );
    bytes.extend(Frame::End(RelayEnd::Complete {}).encode()?);
    port.push(Ok(frame_reply(vec![bytes])));
    port.push(Ok(frame_reply(vec![head_data(MAX_DATA_BYTES)?])));
    port.push(Ok(frame_reply(vec![vec![0; 4 * MAX_DATA_BYTES]])));
    let client = port.caller(Limits::default())?;
    assert_eq!(
        read_body(&client, request()?).await?.1.len(),
        2 * MAX_DATA_BYTES
    );
    let limited = client.with_limits(Limits {
        max_response_body_bytes: 8,
        ..Limits::default()
    })?;
    let response = limited.execute(request()?, control()).await?;
    let result = response.into_body().next_chunk().await.transpose();
    assert!(
        matches!(result, Err(f) if f.kind() == ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes))
    );
    assert_eq!(
        failure(&client, false).await?.kind(),
        ErrorKind::LimitExceeded(LimitKind::ResponseChunkBytes)
    );
    Ok(())
}

#[tokio::test]
async fn opaque_fetch_failure_and_redirect_never_reprepare() -> TestResult {
    let port = Arc::new(Script::default());
    port.versions()?;
    for kind in [
        HttpTransportErrorKind::Exchange,
        HttpTransportErrorKind::InvalidRequest,
    ] {
        port.push(Err(HttpTransportError::new(
            kind,
            "fixture exchange failed",
        )));
    }
    port.push(Ok(reply(
        307,
        vec![
            ("location", b"https://other.invalid/v2/relay".to_vec()),
            (ERROR_HEADER, b"busy".to_vec()),
        ],
        vec![],
    )));
    port.push(Ok(reply(503, vec![], vec![])));
    port.push(Ok(frame_reply(vec![
        Frame::End(RelayEnd::UpstreamFailed {
            phase: WirePhase::Connect,
            transmission: WireTransmission::NotStarted,
            kind: WireFailureKind::Io,
            timeout: false,
        })
        .encode()?,
    ])));
    let client = port.caller(Limits::default())?;
    let opaque = failure(&client, false).await?;
    assert_eq!(opaque.phase(), Phase::RequestWriteOrResponseHead);
    assert_eq!(opaque.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(
        failure(&client, false).await?.transmission(),
        TransmissionFact::NotStarted
    );
    for _ in 0..2 {
        let unmarked = failure(&client, false).await?;
        assert_eq!(unmarked.phase(), Phase::ResponseHead);
        assert_eq!(
            unmarked.transmission(),
            TransmissionFact::MayHaveTransmitted
        );
    }
    let measured = failure(&client, false).await?;
    assert_eq!(measured.phase(), Phase::Connect);
    assert_eq!(measured.transmission(), TransmissionFact::NotStarted);
    assert_eq!(port.envelopes()?.len(), 5);
    Ok(())
}

#[tokio::test]
async fn a_fence_move_reprepares_with_a_new_ticket_and_scope() -> TestResult {
    use plakous_providers::gateway::protocol::resume::{Reserve, TRANSMISSION_HEADER};
    let port = live_script()?;
    let mut moved = facts()?;
    moved.credential.generation = Some(GENERATION + 1);
    port.refusal(GatewayRefusal::FenceMoved {
        facts: Box::new(moved),
    })?;
    let instance = facts()?.instance;
    port.push(Ok(reply(
        200,
        vec![],
        vec![call::encode(&Transmission {
            instance,
            id: plakous_providers::gateway::protocol::UuidText::new(
                "00000000-0000-0000-0000-000000000099",
            )?,
        })?],
    )));
    let mut output = head_data(1)?;
    output.extend(Frame::End(RelayEnd::Complete {}).encode()?);
    port.push(Ok(frame_reply(vec![output])));
    let client = port.caller(Limits::default())?;
    let (fence, dispatches) = dispatch_fence();
    let mut body = client
        .execute(
            request()?,
            control()
                .with_resumable_relay()
                .with_dispatch_fence(Some(fence)),
        )
        .await?
        .into_body();
    while let Some(chunk) = body.next_chunk().await {
        chunk?;
    }
    let requests = port.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    let first: Reserve = call::decode(requests[1].body_bytes())?;
    let second: Reserve = call::decode(requests[3].body_bytes())?;
    assert_eq!(first.attempt, 0);
    assert_eq!(second.attempt, 1);
    assert_eq!(first.operation, second.operation);
    assert_ne!(first.relay_scope, second.relay_scope);
    let ticket = |index: usize| {
        requests[index]
            .headers()
            .iter()
            .find(|(name, _)| name == TRANSMISSION_HEADER)
            .unwrap()
            .1
            .as_slice()
    };
    assert_ne!(ticket(2), ticket(4));
    assert_dispatch_replacement(&dispatches, plakous_model::ModelDispatchRetry::ProvenUnsent);
    Ok(())
}

type Dispatches = Arc<Mutex<Vec<(String, Option<plakous_model::ModelDispatchRetry>)>>>;

fn dispatch_fence() -> (plakous_model::ModelDispatchFence, Dispatches) {
    let dispatches = Dispatches::default();
    let retained = dispatches.clone();
    let fence = plakous_model::ModelDispatchFence::new(move |locator, proof| {
        match locator {
            Some(locator) => retained.lock().unwrap().push((locator.reference, proof)),
            None => return Box::pin(std::future::ready(false)),
        }
        Box::pin(std::future::ready(true))
    });
    (fence, dispatches)
}

fn assert_dispatch_replacement(dispatches: &Dispatches, proof: plakous_model::ModelDispatchRetry) {
    let records = dispatches.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].1, None);
    assert_eq!(records[1].1, Some(proof));
    assert_ne!(records[0].0, records[1].0);
}

#[cfg(feature = "exchange")]
#[tokio::test(start_paused = true)]
async fn a_429_retry_and_401_refresh_each_admit_a_fresh_v3_transmission() -> TestResult {
    use plakous_providers::exchange::attempt::{
        LedgerPolicy, PhysicalRequestLedger, PhysicalRequestOutcome,
    };
    use plakous_providers::exchange::family::{
        FamilyExchange, FamilyExchangeHooks, Generation, GenerationEnd, Reauthorization,
        RetryDelivery, RetryFailure,
    };

    struct ScriptedExchange {
        ledger: PhysicalRequestLedger,
        client: Client,
        fence: plakous_model::ModelDispatchFence,
        reauthorized: Vec<bool>,
    }

    impl FamilyExchangeHooks for ScriptedExchange {
        type Result = u16;
        type Terminal = u16;

        fn ledger(&self) -> &PhysicalRequestLedger {
            &self.ledger
        }
        fn dispatch_fence(&self) -> Option<&plakous_model::ModelDispatchFence> {
            Some(&self.fence)
        }

        async fn exchange(&mut self, _: Generation) -> GenerationEnd<u16> {
            self.ledger.physical_request_started().unwrap();
            let response = self
                .client
                .execute(
                    request().unwrap(),
                    control()
                        .with_resumable_relay()
                        .with_dispatch_fence(Some(self.fence.clone())),
                )
                .await
                .unwrap();
            let status = response.status().as_u16();
            let mut body = response.into_body();
            while let Some(frame) = body.next_chunk().await {
                frame.unwrap();
            }
            self.ledger
                .physical_request_finished(PhysicalRequestOutcome::DefiniteRejection)
                .unwrap();
            match status {
                401 => GenerationEnd::Renew(status),
                429 => GenerationEnd::Retry {
                    terminal: status,
                    failure: RetryFailure::status(status, true, None, String::new()).unwrap(),
                },
                _ => GenerationEnd::Finished(status),
            }
        }
        fn announce_retry(
            &mut self,
            _: plakous_model::ModelRetry,
        ) -> impl Future<Output = bool> + Send {
            std::future::ready(true)
        }
        fn reauthorize(&mut self, renew: bool) -> impl Future<Output = Reauthorization> + Send {
            self.reauthorized.push(renew);
            std::future::ready(Reauthorization::Send(None))
        }
        fn finish(&mut self, terminal: u16, _: bool) -> impl Future<Output = u16> + Send {
            std::future::ready(terminal)
        }
        fn cancelled(&mut self) -> u16 {
            0
        }
        fn deadline(&mut self, terminal: u16) -> impl Future<Output = u16> + Send {
            std::future::ready(terminal)
        }
    }

    for status in [429, 401] {
        let port = live_script()?;
        let mut refusal = Frame::Head(Head {
            status,
            headers: vec![],
        })
        .encode()?;
        refusal.extend(Frame::End(RelayEnd::Complete {}).encode()?);
        port.push(Ok(frame_reply(vec![refusal])));
        port.push(Ok(reply(
            200,
            vec![],
            vec![call::encode(&Transmission {
                instance: facts()?.instance,
                id: plakous_providers::gateway::protocol::UuidText::new(
                    "00000000-0000-0000-0000-000000000099",
                )?,
            })?],
        )));
        let mut output = Frame::Head(Head {
            status: 200,
            headers: vec![],
        })
        .encode()?;
        output.extend(Frame::End(RelayEnd::Complete {}).encode()?);
        port.push(Ok(frame_reply(vec![output])));
        let (fence, dispatches) = dispatch_fence();
        let ledger = PhysicalRequestLedger::new(LedgerPolicy::RESPONSES_FAMILY);
        ledger.admit_service()?;
        let mut exchange = ScriptedExchange {
            ledger,
            client: port.caller(Limits::default())?,
            fence,
            reauthorized: Vec::new(),
        };
        let result = FamilyExchange {
            timeout: std::time::Duration::from_secs(5),
            hard_deadline: None,
            turn_rooted: true,
            redispatch_available: true,
            retry_delivery: RetryDelivery::BeforeDelay,
        }
        .run(&mut exchange, &plakous_model::CancellationToken::new())
        .await;
        assert_eq!(result, 200);
        assert_eq!(exchange.reauthorized, vec![status == 401]);
        assert_eq!(
            port.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.url().ends_with("/v3/relay"))
                .count(),
            2
        );
        assert_dispatch_replacement(&dispatches, plakous_model::ModelDispatchRetry::Refused);
    }
    Ok(())
}

#[tokio::test]
async fn an_already_claimed_refusal_cannot_prove_the_original_unsent() -> TestResult {
    let port = live_script()?;
    port.refusal(GatewayRefusal::AlreadyClaimed {})?;
    let failure = port
        .caller(Limits::default())?
        .execute(request()?, control().with_resumable_relay())
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(failure.cause(), Some("gateway_already_claimed"));
    Ok(())
}

#[tokio::test]
async fn a_failed_reservation_has_its_own_cause_and_cannot_send_a_relay() -> TestResult {
    for (refusal, cause) in [
        (
            Some(GatewayRefusal::AccountDisabled {}),
            "gateway_account_disabled",
        ),
        (Some(GatewayRefusal::ScopeDenied {}), "gateway_scope_denied"),
        (None, "gateway_reservation"),
    ] {
        let port = Arc::new(Script::default());
        port.versions()?;
        if let Some(refusal) = refusal {
            port.refusal(refusal)?;
        } else {
            port.push(Err(HttpTransportError::new(
                HttpTransportErrorKind::Exchange,
                "fixture exchange failed",
            )));
        }
        let failure = port
            .caller(Limits::default())?
            .execute(request()?, control().with_resumable_relay())
            .await
            .unwrap_err();
        assert_eq!(failure.transmission(), TransmissionFact::NotStarted);
        assert_eq!(failure.cause(), Some(cause));
        let requests = port.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].url().ends_with("/v3/reserve"));
    }
    Ok(())
}

#[tokio::test]
async fn only_a_proven_same_account_forward_move_reprepares_within_the_bound() -> TestResult {
    let port = Arc::new(Script::default());
    port.versions()?;
    for generation in 0..=u64::from(MAX_FENCE_REPREPARATIONS) {
        let mut moved = facts()?;
        moved.credential.generation = Some(GENERATION + 1 + generation);
        port.refusal(GatewayRefusal::FenceMoved {
            facts: Box::new(moved),
        })?;
    }
    port.refusal(GatewayRefusal::FenceMoved {
        facts: Box::new(facts()?),
    })?;
    let mut other_account = facts()?;
    other_account.account = GatewayAccount::new(format!("{ACCOUNT}/other"))?;
    port.refusal(GatewayRefusal::FenceMoved {
        facts: Box::new(other_account),
    })?;
    let client = port.caller(Limits::default())?;
    for exact_fence in [false, true, false] {
        let failure = failure(&client, exact_fence).await?;
        assert_eq!(failure.transmission(), TransmissionFact::NotStarted);
        assert_eq!(failure.cause(), Some("gateway_fence_moved"));
    }
    let sent = port.envelopes()?;
    assert_eq!(sent.len(), usize::try_from(MAX_FENCE_REPREPARATIONS)? + 3);
    for (index, envelope) in sent
        .iter()
        .take(usize::try_from(MAX_FENCE_REPREPARATIONS)? + 1)
        .enumerate()
    {
        assert_eq!(envelope.attempt, u32::try_from(index)?);
        assert_eq!(
            envelope.expected.generation,
            GENERATION + u64::try_from(index)?
        );
        assert_eq!(envelope.operation, sent[0].operation);
    }
    assert!(
        sent.iter()
            .rev()
            .take(2)
            .all(|wire| wire.attempt == 0 && wire.expected.generation == GENERATION)
    );
    Ok(())
}

/// Fixture adapter: the exact private origin is bound to one real TCP
/// listener. This is an HTTP request per exchange, not a socket tunnel.
struct Loopback {
    origin: Origin,
    client: Client,
}

impl HttpTransport for Loopback {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let origin = self.origin.clone();
        let client = self.client.clone();
        Box::pin(async move {
            let invalid = || {
                HttpTransportError::new(
                    HttpTransportErrorKind::InvalidRequest,
                    "invalid fixture request",
                )
            };
            let path = request
                .url()
                .strip_prefix("http://gateway.invalid/")
                .ok_or_else(invalid)?;
            let method = Method::from_bytes(request.method().as_bytes()).map_err(|_| invalid())?;
            let mut headers = HeaderMap::new();
            for (name, value) in request.headers() {
                headers.append(
                    HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?,
                    HeaderValue::from_bytes(value).map_err(|_| invalid())?,
                );
            }
            let request = Request::new(
                origin,
                method,
                &format!("/{path}"),
                headers,
                Bytes::copy_from_slice(request.body_bytes()),
                client.limits(),
            )
            .map_err(|_| invalid())?;
            let response = client.execute(request, control()).await.map_err(|_| {
                HttpTransportError::new(
                    HttpTransportErrorKind::Exchange,
                    "loopback exchange failed",
                )
            })?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
                .collect();
            let body = stream::unfold(response.into_body(), |mut body| async move {
                body.next_chunk().await.map(|chunk| {
                    let bytes = chunk.map(|bytes| bytes.to_vec()).map_err(|_| {
                        HttpTransportError::new(
                            HttpTransportErrorKind::Body,
                            "loopback body failed",
                        )
                    });
                    (bytes, body)
                })
            });
            Ok(HttpResponse::new(status, headers, Box::pin(body)))
        })
    }
}

#[tokio::test]
async fn bound_http_matches_native_on_a_keyed_loopback_gateway() -> TestResult {
    use plakous_providers::transport::relay_server::Peer;
    use std::net::SocketAddr;

    let gateway = FixtureGateway::new(
        vec![("authorization".to_owned(), b"fixture-upstream".to_vec())],
        Some(CALLER_KEY.to_owned()),
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address: SocketAddr = listener.local_addr()?;
    let server = gateway.clone();
    let accept = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        for _ in 0..6 {
            let (stream, peer) = listener.accept().await?;
            let server = server.clone();
            connections.spawn(async move { server.serve_peer(stream, Peer::Tcp(peer)).await });
        }
        while let Some(result) = connections.join_next().await {
            result??;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    });
    let transport = Arc::new(Loopback {
        origin: Origin::loopback_http(address.ip(), address.port())?,
        client: Client::new_http1(Limits::default())?,
    });
    let mut received = Vec::new();
    for relay in [
        RelayClient::new(GatewayEndpoint::Tcp(address), Some(caller_key()))?,
        RelayClient::with_http_transport(transport, caller_key())?,
    ] {
        assert_eq!(relay.version(&control()).await?, PROTOCOL_VERSION);
        let client = Client::new_http1(Limits::default())?.with_relay(Arc::new(relay));
        let relayed = read_body(&client, request()?).await?;
        assert_eq!(relayed.0, StatusCode::OK);
        received.push(relayed.1);
        gateway.push(super::GatewayScript::Refuse(GatewayRefusal::ScopeDenied {}));
        let refused = failure(&client, false).await?;
        assert_eq!(refused.cause(), Some("gateway_scope_denied"));
        assert_eq!(refused.transmission(), TransmissionFact::NotStarted);
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), accept).await???;
    assert_eq!(received[0], received[1]);
    assert_eq!(gateway.dials(), 2);
    let upstream = gateway.captured();
    assert_eq!(upstream[0].http, upstream[1].http);
    Ok(())
}
