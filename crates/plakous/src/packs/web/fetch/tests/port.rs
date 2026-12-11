//! The Fetch-port path a wasm32 host runs `fetch_url` on, over a scripted
//! port: the pack itself refuses reserved names and non-public literal
//! addresses on every hop, never follows a redirect the port reports
//! without re-checking it, and keeps the native body cap and deadline.

use futures_util::stream;
use plakous_model::{HttpResponse, HttpResponseFuture, HttpTransportErrorKind};

use super::*;

/// One scripted answer of the port.
enum Answer {
    Reply(u16, Vec<(&'static str, &'static str)>, Vec<Vec<u8>>),
    /// A head whose body never arrives.
    StalledBody,
    Fail,
}

/// A host Fetch port answering exact URLs and recording each request.
#[derive(Default)]
struct Port {
    answers: Mutex<BTreeMap<String, Answer>>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl Port {
    fn with(answers: Vec<(&str, Answer)>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(
                answers
                    .into_iter()
                    .map(|(url, answer)| (url.to_owned(), answer))
                    .collect(),
            ),
            sent: Mutex::default(),
        })
    }

    fn sent_urls(&self) -> Vec<String> {
        self.sent.lock().map_or_default(|sent| {
            sent.iter()
                .map(|request| request.url().to_owned())
                .collect()
        })
    }
}

impl HttpTransport for Port {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let answer = self
            .answers
            .lock()
            .ok()
            .and_then(|mut answers| answers.remove(request.url()));
        if let Ok(mut sent) = self.sent.lock() {
            sent.push(request);
        }
        Box::pin(async move {
            match answer {
                Some(Answer::Reply(status, headers, chunks)) => Ok(HttpResponse::new(
                    status,
                    headers
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value.as_bytes().to_vec()))
                        .collect(),
                    Box::pin(stream::iter(chunks.into_iter().map(Ok))),
                )),
                Some(Answer::StalledBody) => Ok(HttpResponse::new(
                    200,
                    Vec::new(),
                    Box::pin(stream::pending()),
                )),
                Some(Answer::Fail) | None => Err(HttpTransportError::new(
                    HttpTransportErrorKind::Exchange,
                    "host fetch exchange failed",
                )),
            }
        })
    }
}

fn fetcher(port: &Arc<Port>, limits: FetchUrlLimits) -> TestResult<Fetcher> {
    let port: Arc<dyn HttpTransport + Send + Sync> = Arc::clone(port) as _;
    let pack = FetchUrlPack::over_fetch(limits, UA, port)?;
    Ok(Arc::into_inner(pack.fetcher).ok_or("fetcher is shared")?)
}

/// One call as the tool parses it from the model's arguments.
async fn fetch(port: &Arc<Port>, url: &str, max_bytes: usize) -> Result<Fetched, FetchError> {
    let fetcher =
        fetcher(port, FetchUrlLimits::default()).map_err(|_| FetchError::Unrequestable)?;
    let call = Call::parse(
        json!({"url": url, "max_bytes": max_bytes}),
        FetchUrlLimits::default(),
    )
    .map_err(|_| FetchError::Unrequestable)?;
    fetcher
        .fetch(&call, Instant::now() + Duration::from_secs(10))
        .await
}

fn ok(body: &str) -> Answer {
    Answer::Reply(
        200,
        vec![("content-type", "text/plain")],
        vec![body.as_bytes().to_vec()],
    )
}

fn redirect(status: u16, location: &'static str) -> Answer {
    Answer::Reply(status, vec![("Location", location)], Vec::new())
}

#[tokio::test]
async fn reserved_names_and_non_public_literals_are_refused_before_the_port_sees_them() -> TestResult
{
    for (url, local_name) in [
        ("https://localhost/", true),
        ("https://api.LOCALHOST./", true),
        ("https://metadata.google.internal/computeMetadata/v1/", true),
        ("https://127.0.0.1:8443/", false),
        ("https://[::1]/", false),
        ("https://169.254.169.254/latest/meta-data/", false),
        ("https://10.1.2.3/", false),
        ("https://100.64.0.1/", false),
        ("https://[fd00:ec2::254]/", false),
        ("https://[::ffff:192.168.1.1]/", false),
        ("https://[64:ff9b::7f00:1]/", false),
    ] {
        let port = Port::with(Vec::new());
        let error = fetch(&port, url, 1024).await.err().ok_or(url)?;
        assert!(
            matches!(&error, FetchError::Refused { local_name: local, .. } if *local == local_name),
            "{url}: {error:?}"
        );
        assert!(port.sent_urls().is_empty(), "{url} reached the port");
    }
    // A public literal address is the port's to connect.
    let port = Port::with(vec![("https://93.184.215.14/", ok("public"))]);
    let fetched = fetch(&port, "https://93.184.215.14/", 1024)
        .await
        .map_err(|error| error.message())?;
    assert_eq!(fetched.body, b"public");
    Ok(())
}

#[tokio::test]
async fn every_redirect_the_port_reports_is_rechecked_before_it_is_sent() -> TestResult {
    let port = Port::with(vec![
        ("https://example.com/a", redirect(302, "/b?x=1")),
        (
            "https://example.com/b?x=1",
            redirect(301, "https://other.example/c"),
        ),
        ("https://other.example/c", ok("done")),
        (
            "https://example.com/rebind",
            redirect(307, "https://127.0.0.1/admin"),
        ),
        (
            "https://example.com/meta",
            redirect(302, "https://metadata.google.internal/"),
        ),
        (
            "https://example.com/down",
            redirect(301, "http://example.com/x#frag"),
        ),
        (
            "https://example.com/creds",
            redirect(302, "https://u:p@example.com/"),
        ),
    ]);
    let fetched = fetch(&port, "https://example.com/a#section", 1024)
        .await
        .map_err(|error| error.message())?;
    assert_eq!(fetched.final_url.as_str(), "https://other.example/c");
    assert_eq!(fetched.body, b"done");
    assert_eq!(
        port.sent_urls(),
        [
            "https://example.com/a",
            "https://example.com/b?x=1",
            "https://other.example/c"
        ],
        "the fragment never leaves and each hop is one request"
    );
    let error = fetch(&port, "https://example.com/rebind", 1024)
        .await
        .err()
        .ok_or("redirect to loopback")?;
    assert!(
        matches!(
            error,
            FetchError::Refused {
                local_name: false,
                ..
            }
        ),
        "{error:?}"
    );
    let error = fetch(&port, "https://example.com/meta", 1024)
        .await
        .err()
        .ok_or("redirect to metadata")?;
    assert!(
        matches!(
            error,
            FetchError::Refused {
                local_name: true,
                ..
            }
        ),
        "{error:?}"
    );
    let error = fetch(&port, "https://example.com/down", 1024)
        .await
        .err()
        .ok_or("downgrade")?;
    assert_eq!(
        error.message(),
        "fetch_url refused a redirect from https to http: http://example.com/x"
    );
    let error = fetch(&port, "https://example.com/creds", 1024)
        .await
        .err()
        .ok_or("credentials")?;
    assert_eq!(
        error.message(),
        "fetch_url refused a redirect: the location must not carry a user name or password"
    );
    let sent = port.sent_urls();
    for refused in [
        "https://127.0.0.1/admin",
        "https://metadata.google.internal/",
    ] {
        assert!(!sent.iter().any(|url| url == refused), "{refused} was sent");
    }
    Ok(())
}

#[tokio::test]
async fn a_sixth_redirect_is_refused() -> TestResult {
    let chain = [
        ("https://example.com/r0", "/r1"),
        ("https://example.com/r1", "/r2"),
        ("https://example.com/r2", "/r3"),
        ("https://example.com/r3", "/r4"),
        ("https://example.com/r4", "/r5"),
        ("https://example.com/r5", "/r6"),
    ];
    let answers = || {
        let mut answers = chain
            .iter()
            .map(|(url, location)| (*url, redirect(302, location)))
            .collect::<Vec<_>>();
        answers.push(("https://example.com/r6", ok("too far")));
        answers
    };
    let error = fetch(&Port::with(answers()), "https://example.com/r0", 1024)
        .await
        .err()
        .ok_or("six redirects")?;
    assert_eq!(error.message(), "fetch_url stopped after 5 redirects");
    assert!(
        fetch(&Port::with(answers()), "https://example.com/r1", 1024)
            .await
            .is_ok(),
        "five redirects are followed"
    );
    Ok(())
}

#[tokio::test]
async fn requests_carry_only_the_pinned_headers() -> TestResult {
    let port = Port::with(vec![("https://example.com/", ok("x"))]);
    fetch(&port, "https://example.com/", 1024)
        .await
        .map_err(|error| error.message())?;
    let sent = port.sent.lock().map_err(|_| "sent")?;
    let [request] = sent.as_slice() else {
        return Err("one request".into());
    };
    assert_eq!(request.method(), "GET");
    assert_eq!(request.body_bytes(), &[] as &[u8]);
    let headers = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str(), String::from_utf8_lossy(value).into_owned()))
        .collect::<Vec<_>>();
    assert_eq!(
        headers,
        [
            ("accept", ACCEPT.to_owned()),
            ("accept-encoding", "identity".to_owned()),
            ("user-agent", UA.to_owned()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn the_body_is_cut_at_the_cap_and_an_error_body_at_its_excerpt() -> TestResult {
    let port = Port::with(vec![
        (
            "https://example.com/big",
            Answer::Reply(
                200,
                vec![("content-type", "text/plain")],
                vec![vec![b'a'; 700], vec![b'b'; 700]],
            ),
        ),
        (
            "https://example.com/error",
            Answer::Reply(503, Vec::new(), vec![vec![b'e'; 20_000]]),
        ),
        ("https://example.com/fail", Answer::Fail),
    ]);
    let fetched = fetch(&port, "https://example.com/big", 1000)
        .await
        .map_err(|error| error.message())?;
    assert!(fetched.truncated);
    assert_eq!(fetched.body.len(), 1000);
    assert_eq!(&fetched.body[699..701], b"ab");
    let fetched = fetch(&port, "https://example.com/error", 1_000_000)
        .await
        .map_err(|error| error.message())?;
    assert_eq!(fetched.status.as_u16(), 503);
    assert!(fetched.truncated);
    assert_eq!(fetched.body.len(), content::ERROR_BODY_BYTES);
    let error = fetch(&port, "https://example.com/fail", 1024)
        .await
        .err()
        .ok_or("failed exchange")?;
    assert_eq!(
        error.message(),
        "fetch_url could not fetch from example.com: host fetch exchange failed"
    );
    Ok(())
}

#[tokio::test]
async fn the_whole_fetch_deadline_bounds_a_stalled_body() -> TestResult {
    let port = Port::with(vec![("https://example.com/stall", Answer::StalledBody)]);
    let fetcher = fetcher(&port, FetchUrlLimits::new(1024, 1).ok_or("limits")?)?;
    let started = Instant::now();
    let error = fetcher
        .fetch(
            &Call {
                url: Url::parse("https://example.com/stall")?,
                max_bytes: 1024,
            },
            started + Duration::from_secs(1),
        )
        .await
        .err()
        .ok_or("stalled body")?;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(error.message(), "fetch_url timed out after 1 s");
    Ok(())
}
